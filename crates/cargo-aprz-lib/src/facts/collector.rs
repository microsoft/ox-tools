// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Two-wave HTTP client for the public cargo-aprz Fact Service.

use core::time::Duration;
use std::sync::{Arc, Mutex};

use cargo_aprz_protocol::{
    CodePayload, CoveragePayload, CrateCatalogPayload, DocsPayload, GitPayload, HostingPayload, OwnerPayloadKind, RepoSpec, StatusEnvelope,
    VersionCatalogPayload, code_url_path, coverage_url_path, crate_url_path, docs_url_path, git_url_path, hosting_url_path,
    version_url_path,
};
use compact_str::CompactString;
use fetch::HttpClient;
use fetch::http::header::ACCEPT;
use fetch::tokio::TokioDeps;
use futures_util::future::join_all;
use jiff::Timestamp;
use jiff::civil::Date;
use ohno::{IntoAppError, app_err};
use semver::Version;
use tick::{Clock, FutureExt, Stopwatch};
use tokio::sync::OnceCell;
use url::Url;

use super::advisories::{AdvisoryCounts, AdvisoryData};
use super::codebase::{CodeData, GitData};
use super::coverage::CoverageData;
use super::crates::{CrateOverallData, CrateVersionData, CratesData, Owner, OwnerKind, RustEdition};
use super::docs::{DocsData, DocsMetrics};
use super::hosting::{HostingData, hosting_data_from_payload_at};
use super::progress::Progress;
use super::{BugLabelMatcher, CrateFacts, CrateRef, CrateSpec, ProviderResult};
use crate::{HashMap, HashSet, Result};

const POLL_INTERVAL_MIN: Duration = Duration::from_secs(1);
const POLL_INTERVAL_MAX: Duration = Duration::from_secs(30);

type RepositoryMemo = Arc<Mutex<HashMap<RepoSpec, Arc<OnceCell<Result<Arc<RepositoryFacts>>>>>>>;
type CatalogMemo = Arc<Mutex<HashMap<Arc<str>, Arc<OnceCell<Result<Arc<StatusEnvelope<CrateCatalogPayload>>>>>>>>;

/// Retrieves all shared facts through independent, multiplexed HTTP resources.
pub struct Collector {
    backend_url: Url,
    wait_timeout: Duration,
    http: HttpClient,
    clock: Clock,
    bug_labels: Arc<BugLabelMatcher>,
    progress: Arc<dyn Progress>,
}

impl core::fmt::Debug for Collector {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Collector")
            .field("backend_url", &self.backend_url)
            .field("wait_timeout", &self.wait_timeout)
            .finish_non_exhaustive()
    }
}

impl Collector {
    /// Builds a direct Fact Service client.
    #[must_use]
    pub fn new(backend_url: Url, wait_timeout: Duration, bug_labels: Arc<BugLabelMatcher>, progress: impl Progress + 'static) -> Self {
        Self::new_with_clock(backend_url, wait_timeout, bug_labels, progress, Clock::new_tokio())
    }

    fn new_with_clock(
        backend_url: Url,
        wait_timeout: Duration,
        bug_labels: Arc<BugLabelMatcher>,
        progress: impl Progress + 'static,
        clock: Clock,
    ) -> Self {
        let http = HttpClient::builder_tokio(TokioDeps::default())
            .tls_options(fetch::tls::TlsOptions::new_rustls())
            .insecure_allow_http()
            .build();
        Self {
            backend_url,
            wait_timeout,
            http,
            clock,
            bug_labels,
            progress: Arc::new(progress),
        }
    }

    /// Collects each requested crate through Wave 1 and deduplicated Wave 2 requests.
    ///
    /// # Errors
    ///
    /// Returns an error for transport, protocol, server, or overall wait-timeout failures.
    pub async fn collect(&self, crate_refs: &[CrateRef], _include_suggestions: bool) -> Result<impl Iterator<Item = CrateFacts>> {
        if crate_refs.is_empty() {
            return Ok(Vec::new().into_iter());
        }

        self.progress.set_phase("Retrieving facts");
        let stopwatch = self.clock.stopwatch();
        let repository_requests: RepositoryMemo = Arc::new(Mutex::new(HashMap::default()));
        let catalog_requests: CatalogMemo = Arc::new(Mutex::new(HashMap::default()));
        let references = deduplicate(crate_refs);
        let references = references.iter().map(|reference| {
            self.collect_one(
                reference,
                &stopwatch,
                Arc::clone(&repository_requests),
                Arc::clone(&catalog_requests),
            )
        });
        let facts = join_all(references).await.into_iter().collect::<Result<Vec<_>>>()?;
        self.progress.done();
        Ok(facts.into_iter())
    }

    async fn collect_one(
        &self,
        reference: &CrateRef,
        stopwatch: &Stopwatch,
        repository_requests: RepositoryMemo,
        catalog_requests: CatalogMemo,
    ) -> Result<CrateFacts> {
        let crate_envelope = self.crate_catalog(reference.name(), stopwatch, catalog_requests).await?;
        let Some(crate_data) = crate_envelope.data().cloned() else {
            return Ok(missing_crate(reference, ProviderResult::CrateNotFound));
        };

        let version = match reference.version_arc() {
            Some(version) => version,
            None => Arc::new(
                Version::parse(&crate_data.latest_version)
                    .into_app_err_with(|| format!("parsing latest version for crate '{}'", reference.name()))?,
            ),
        };
        let spec = CrateSpec::from_arcs(reference.name_arc(), Arc::clone(&version));
        let version_text = version.to_string();

        let version_path = version_url_path(reference.name(), &version_text);
        let code_path = code_url_path(reference.name(), &version_text);
        let docs_path = docs_url_path(reference.name(), &version_text);
        let version_request = self.fetch_terminal::<VersionCatalogPayload>(&version_path, stopwatch);
        let code_request = self.fetch::<CodePayload>(&code_path, stopwatch);
        let docs_request = self.fetch::<DocsPayload>(&docs_path, stopwatch);
        let version_and_repository = async {
            let version_result = version_request.await?;
            let repository = match version_result.data().and_then(|data| data.repo_spec.as_ref()) {
                Some(repo) => Some(self.repository_facts(repo, stopwatch, Arc::clone(&repository_requests)).await?),
                None => None,
            };
            Ok::<_, ohno::AppError>((version_result, repository))
        };
        let ((version_result, repo_facts), code_result, docs_result) =
            tokio::try_join!(version_and_repository, code_request, docs_request)?;

        let StatusEnvelope::Ready { data: version_data, .. } = version_result else {
            return Ok(missing_version(spec));
        };
        let code_data = code_result
            .data()
            .map(|payload| CodeData {
                source_files_analyzed: payload.source_files_analyzed,
                source_files_with_errors: payload.source_files_with_errors,
                production_lines: payload.production_lines,
                test_lines: payload.test_lines,
                comment_lines: payload.comment_lines,
                unsafe_count: payload.unsafe_count,
                example_count: payload.example_count,
            })
            .map_or_else(unavailable, ProviderResult::Found);
        let docs_data = docs_result
            .data()
            .map(|payload| DocsData {
                metrics: DocsMetrics {
                    doc_coverage_percentage: payload.doc_coverage_percentage,
                    public_api_elements: payload.public_api_elements,
                    undocumented_elements: payload.undocumented_elements,
                    examples_in_docs: payload.examples_in_docs,
                    has_crate_level_docs: payload.has_crate_level_docs,
                    broken_doc_links: payload.broken_doc_links,
                },
            })
            .map_or_else(unavailable, ProviderResult::Found);

        let (git_data, hosting_data, coverage_data) = repo_facts.map_or_else(
            || (unavailable(), unavailable(), unavailable()),
            |facts| (facts.git.clone(), facts.hosting.clone(), facts.coverage.clone()),
        );

        let total_advisories = AdvisoryCounts::from(crate_data.total_advisories.clone());
        Ok(CrateFacts {
            crate_spec: match version_data.repo_spec {
                Some(ref repo) => CrateSpec::from_arcs_with_repo(reference.name_arc(), version, repo.clone()),
                None => spec,
            },
            crates_data: ProviderResult::Found(combine_catalog(crate_data, &version_data)?),
            hosting_data,
            advisory_data: ProviderResult::Found(AdvisoryData {
                per_version: AdvisoryCounts::from(version_data.advisories),
                total: total_advisories,
            }),
            code_data,
            git_data,
            coverage_data,
            docs_data,
        })
    }

    async fn repository_facts(&self, repo: &RepoSpec, stopwatch: &Stopwatch, requests: RepositoryMemo) -> Result<Arc<RepositoryFacts>> {
        let cell = {
            let mut requests = requests.lock().expect("repository memo lock is not poisoned");
            Arc::clone(requests.entry(repo.clone()).or_default())
        };
        match cell
            .get_or_init(|| async {
                let git_path = git_url_path(repo);
                let hosting_path = hosting_url_path(repo);
                let coverage_path = coverage_url_path(repo);
                let (git, hosting, coverage) = tokio::try_join!(
                    self.fetch::<GitPayload>(&git_path, stopwatch),
                    self.fetch::<HostingPayload>(&hosting_path, stopwatch),
                    self.fetch::<CoveragePayload>(&coverage_path, stopwatch),
                )?;

                Ok(Arc::new(RepositoryFacts {
                    git: git
                        .data()
                        .map(|payload| -> Result<GitData> {
                            Ok(GitData {
                                workflows_detected: payload.workflows_detected,
                                miri_detected: payload.miri_detected,
                                clippy_detected: payload.clippy_detected,
                                contributors: payload.contributors,
                                commits_last_90_days: payload.commits_last_90_days,
                                commits_last_180_days: payload.commits_last_180_days,
                                commits_last_365_days: payload.commits_last_365_days,
                                commit_count: payload.commit_count,
                                first_commit_at: timestamp(payload.first_commit_at, "git first_commit_at")?,
                                last_commit_at: timestamp(payload.last_commit_at, "git last_commit_at")?,
                            })
                        })
                        .transpose()?
                        .map_or_else(unavailable, ProviderResult::Found),
                    hosting: hosting
                        .data()
                        .map(|payload| -> Result<HostingData> {
                            hosting_data_from_payload_at(
                                payload,
                                &self.bug_labels,
                                timestamp(payload.collected_at, "hosting collected_at")?,
                            )
                        })
                        .transpose()?
                        .map_or_else(unavailable, ProviderResult::Found),
                    coverage: coverage
                        .data()
                        .map(|payload| CoverageData {
                            code_coverage_percentage: payload.code_coverage_percentage,
                        })
                        .map_or_else(unavailable, ProviderResult::Found),
                }))
            })
            .await
        {
            Ok(facts) => Ok(Arc::clone(facts)),
            Err(error) => Err(app_err!("{error:#}")),
        }
    }

    async fn crate_catalog(
        &self,
        name: &str,
        stopwatch: &Stopwatch,
        requests: CatalogMemo,
    ) -> Result<Arc<StatusEnvelope<CrateCatalogPayload>>> {
        let cell = {
            let mut requests = requests.lock().expect("catalog memo lock is not poisoned");
            Arc::clone(requests.entry(Arc::from(name)).or_default())
        };
        match cell
            .get_or_init(|| async {
                let path = crate_url_path(name);
                self.fetch_terminal(&path, stopwatch).await.map(Arc::new)
            })
            .await
        {
            Ok(envelope) => Ok(Arc::clone(envelope)),
            Err(error) => Err(app_err!("{error:#}")),
        }
    }

    async fn fetch<T>(&self, path: &str, stopwatch: &Stopwatch) -> Result<StatusEnvelope<T>>
    where
        T: serde::de::DeserializeOwned,
    {
        self.fetch_with_polling(path, stopwatch, true).await
    }

    async fn fetch_terminal<T>(&self, path: &str, stopwatch: &Stopwatch) -> Result<StatusEnvelope<T>>
    where
        T: serde::de::DeserializeOwned,
    {
        self.fetch_with_polling(path, stopwatch, false).await
    }

    async fn fetch_with_polling<T>(&self, path: &str, stopwatch: &Stopwatch, poll_pending: bool) -> Result<StatusEnvelope<T>>
    where
        T: serde::de::DeserializeOwned,
    {
        let url = self
            .backend_url
            .join(path)
            .into_app_err_with(|| format!("building Fact Service URL for '{path}'"))?;
        loop {
            let remaining = self.wait_timeout.checked_sub(stopwatch.elapsed()).ok_or_else(|| {
                app_err!(
                    "Fact Service retrieval timed out after {} seconds while waiting for pending data",
                    self.wait_timeout.as_secs()
                )
            })?;
            let response = self
                .http
                .request(fetch::Method::GET, url.as_str())
                .header(ACCEPT.as_str(), "application/json")
                .fetch()
                .timeout(&self.clock, remaining)
                .await
                .map_err(|cause| app_err!("Fact Service retrieval timed out for '{url}': {cause}"))?
                .into_app_err_with(|| format!("requesting Fact Service URL '{url}'"))?;
            if response.status() != fetch::StatusCode::OK {
                return Err(app_err!("Fact Service URL '{url}' returned HTTP {}", response.status().as_u16()));
            }
            let remaining = self.wait_timeout.checked_sub(stopwatch.elapsed()).ok_or_else(|| {
                app_err!(
                    "Fact Service retrieval timed out after {} seconds while waiting for pending data",
                    self.wait_timeout.as_secs()
                )
            })?;
            let bytes = response
                .into_body()
                .into_bytes()
                .timeout(&self.clock, remaining)
                .await
                .map_err(|cause| app_err!("Fact Service response timed out for '{url}': {cause}"))?
                .into_app_err_with(|| format!("reading Fact Service response from '{url}'"))?
                .to_bytes();
            let envelope: StatusEnvelope<T> =
                serde_json::from_slice(&bytes).into_app_err_with(|| format!("decoding Fact Service response from '{url}'"))?;
            if let StatusEnvelope::Pending { retry_after_seconds, .. } = envelope {
                if !poll_pending {
                    return Err(app_err!("catalog Fact Service URL '{url}' returned an invalid pending response"));
                }
                let retry_after = Duration::from_secs(u64::from(retry_after_seconds)).clamp(POLL_INTERVAL_MIN, POLL_INTERVAL_MAX);
                let remaining = self.wait_timeout.checked_sub(stopwatch.elapsed()).ok_or_else(|| {
                    app_err!(
                        "Fact Service retrieval timed out after {} seconds while waiting for pending data",
                        self.wait_timeout.as_secs()
                    )
                })?;
                if retry_after >= remaining {
                    return Err(app_err!(
                        "Fact Service retrieval timed out after {} seconds while waiting for pending data",
                        self.wait_timeout.as_secs()
                    ));
                }
                self.clock.delay(retry_after).await;
            } else {
                return Ok(envelope);
            }
        }
    }
}

#[derive(Debug)]
struct RepositoryFacts {
    git: ProviderResult<GitData>,
    hosting: ProviderResult<HostingData>,
    coverage: ProviderResult<CoverageData>,
}

fn combine_catalog(crate_data: CrateCatalogPayload, version_data: &VersionCatalogPayload) -> Result<CratesData> {
    let overall = CrateOverallData {
        created_at: timestamp(crate_data.created_at, "crate created_at")?,
        updated_at: timestamp(crate_data.updated_at, "crate updated_at")?,
        repository: crate_data
            .repository
            .as_deref()
            .map(Url::parse)
            .transpose()
            .into_app_err("parsing catalog repository URL")?,
        categories: crate_data.categories.into_iter().map(CompactString::from).collect(),
        keywords: crate_data.keywords.into_iter().map(CompactString::from).collect(),
        owners: crate_data
            .owners
            .into_iter()
            .map(|owner| Owner {
                login: CompactString::from(owner.login),
                kind: match owner.kind {
                    OwnerPayloadKind::User => OwnerKind::User,
                    OwnerPayloadKind::Team => OwnerKind::Team,
                },
                name: owner.name.map(CompactString::from),
            })
            .collect(),
        monthly_downloads: monthly_downloads(crate_data.monthly_downloads)?,
        downloads: crate_data.downloads,
        dependents: crate_data.dependents,
        versions_last_90_days: crate_data.versions_last_90_days,
        versions_last_180_days: crate_data.versions_last_180_days,
        versions_last_365_days: crate_data.versions_last_365_days,
    };
    let version = CrateVersionData {
        description: CompactString::from(version_data.description.clone()),
        homepage: version_data
            .homepage
            .as_deref()
            .map(Url::parse)
            .transpose()
            .into_app_err("parsing catalog homepage URL")?,
        documentation: version_data
            .documentation
            .as_deref()
            .map(Url::parse)
            .transpose()
            .into_app_err("parsing catalog documentation URL")?,
        license: CompactString::from(version_data.license.clone()),
        rust_version: CompactString::from(version_data.rust_version.clone()),
        edition: version_data.edition.as_deref().map(parse_edition).transpose()?.flatten(),
        features: version_data
            .features
            .iter()
            .map(|(name, values)| {
                (
                    CompactString::from(name.clone()),
                    values.iter().cloned().map(CompactString::from).collect(),
                )
            })
            .collect(),
        created_at: timestamp(version_data.created_at, "version created_at")?,
        updated_at: timestamp(version_data.updated_at, "version updated_at")?,
        yanked: version_data.yanked,
        downloads: version_data.downloads,
        monthly_downloads: monthly_downloads(version_data.monthly_downloads.clone())?,
    };
    Ok(CratesData::new(version, overall))
}

/// Converts protocol civil months into dates anchored at each month's first day.
fn monthly_downloads(values: Vec<cargo_aprz_protocol::MonthlyDownloadsPayload>) -> Result<Vec<(Date, u64)>> {
    values
        .into_iter()
        .map(|value| {
            if value.month.len() != 7 || value.month.as_bytes().get(4) != Some(&b'-') {
                return Err(app_err!("parsing catalog download month '{}'", value.month));
            }
            let date = format!("{}-01", value.month)
                .parse::<Date>()
                .into_app_err_with(|| format!("parsing catalog download month '{}'", value.month))?;
            Ok((date, value.downloads))
        })
        .collect()
}

fn timestamp(seconds: i64, field: &'static str) -> Result<Timestamp> {
    Timestamp::from_second(seconds).into_app_err_with(|| format!("parsing catalog {field}"))
}

fn parse_edition(value: &str) -> Result<Option<RustEdition>> {
    Ok(Some(match value {
        "2015" => RustEdition::Edition2015,
        "2018" => RustEdition::Edition2018,
        "2021" => RustEdition::Edition2021,
        "2024" => RustEdition::Edition2024,
        "unknown" => RustEdition::Unknown,
        _ => return Err(app_err!("catalog edition '{value}' is not supported")),
    }))
}

fn unavailable<T>() -> ProviderResult<T> {
    ProviderResult::Unavailable("Fact Service reported unavailable".into())
}

fn missing_crate(reference: &CrateRef, result: ProviderResult<CratesData>) -> CrateFacts {
    let spec = reference
        .to_spec()
        .unwrap_or_else(|| CrateSpec::from_arcs(reference.name_arc(), Arc::new(Version::new(0, 0, 0))));
    CrateFacts {
        crate_spec: spec,
        crates_data: result,
        hosting_data: unavailable(),
        advisory_data: unavailable(),
        code_data: unavailable(),
        git_data: unavailable(),
        coverage_data: unavailable(),
        docs_data: unavailable(),
    }
}

fn missing_version(spec: CrateSpec) -> CrateFacts {
    CrateFacts {
        crate_spec: spec,
        crates_data: ProviderResult::VersionNotFound,
        hosting_data: unavailable(),
        advisory_data: unavailable(),
        code_data: unavailable(),
        git_data: unavailable(),
        coverage_data: unavailable(),
        docs_data: unavailable(),
    }
}

fn deduplicate(crate_refs: &[CrateRef]) -> Vec<CrateRef> {
    let mut seen = HashSet::default();
    crate_refs
        .iter()
        .filter(|reference| seen.insert((*reference).clone()))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use cargo_aprz_protocol::MonthlyDownloadsPayload;

    use super::monthly_downloads;

    #[test]
    fn monthly_downloads_accepts_protocol_month() {
        let result = monthly_downloads(vec![MonthlyDownloadsPayload {
            month: "2026-09".to_owned(),
            downloads: 42,
        }])
        .expect("protocol month is valid");

        assert_eq!(result, [(jiff::civil::Date::constant(2026, 9, 1), 42)]);
    }

    #[test]
    fn monthly_downloads_rejects_invalid_month() {
        for invalid in ["2026-9", "2026/09", "2026-13"] {
            let result = monthly_downloads(vec![MonthlyDownloadsPayload {
                month: invalid.to_owned(),
                downloads: 42,
            }]);

            assert!(
                result
                    .expect_err("invalid month is rejected")
                    .to_string()
                    .contains(&format!("parsing catalog download month '{invalid}'"))
            );
        }
    }
}
