// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Two-wave HTTP client for the public cargo-aprz Fact Service.

use core::time::Duration;
use std::sync::atomic::{AtomicU64, Ordering};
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
use futures_util::future::try_join_all;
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

type CatalogMemo = Arc<Mutex<HashMap<Arc<str>, Arc<OnceCell<Result<Arc<StatusEnvelope<CrateCatalogPayload>>>>>>>>;

/// Retrieves all shared facts through independent, multiplexed HTTP resources.
pub struct Collector {
    backend_url: Url,
    wait_timeout: Option<Duration>,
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
    pub fn new(
        backend_url: Url,
        wait_timeout: Option<Duration>,
        bug_labels: Arc<BugLabelMatcher>,
        progress: impl Progress + 'static,
    ) -> Self {
        Self::new_with_clock(backend_url, wait_timeout, bug_labels, progress, Clock::new_tokio())
    }

    fn new_with_clock(
        backend_url: Url,
        wait_timeout: Option<Duration>,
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

    /// Collects each requested crate through the Catalog and dynamic-fact stages.
    ///
    /// # Errors
    ///
    /// Returns an error for transport, protocol, server, or overall wait-timeout failures.
    pub async fn collect(&self, crate_refs: &[CrateRef], _include_suggestions: bool) -> Result<impl Iterator<Item = CrateFacts>> {
        let _progress = ProgressCompletion::new(self.progress.as_ref());
        if crate_refs.is_empty() {
            return Ok(Vec::new().into_iter());
        }

        let stopwatch = self.clock.stopwatch();
        let references = deduplicate(crate_refs);
        let selections = self.collect_catalog(&references, &stopwatch).await?;
        if selections.iter().all(|selection| selection.found().is_none()) {
            return Ok(selections
                .into_iter()
                .map(CatalogSelection::into_facts)
                .collect::<Vec<_>>()
                .into_iter());
        }
        self.collect_dynamic(selections, &stopwatch).await.map(Vec::into_iter)
    }

    /// Loads the deduplicated crate and version Catalog resources in input order.
    async fn collect_catalog(&self, references: &[CrateRef], stopwatch: &Stopwatch) -> Result<Vec<CatalogSelection>> {
        let catalog_requests: CatalogMemo = Arc::new(Mutex::new(HashMap::default()));
        let package_count = references.len();
        let package_count_u64 = u64::try_from(package_count).expect("the number of packages fits in u64");
        let unique_names: Vec<Arc<str>> = references
            .iter()
            .map(CrateRef::name_arc)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let unique_crate_count = unique_names.len();
        let catalog_total = Arc::new(AtomicU64::new(
            u64::try_from(unique_crate_count)
                .expect("the number of unique crates fits in u64")
                .checked_add(package_count_u64)
                .expect("the number of catalog requests fits in u64"),
        ));
        let catalog_completed = Arc::new(AtomicU64::new(0));

        self.set_catalog_progress(
            package_count,
            package_count_u64,
            Arc::clone(&catalog_total),
            Arc::clone(&catalog_completed),
        );

        let catalog_envelopes = try_join_all(unique_names.into_iter().map(|name| {
            let catalog_requests = Arc::clone(&catalog_requests);
            let catalog_completed = Arc::clone(&catalog_completed);
            async move {
                let envelope = self.crate_catalog(&name, stopwatch, catalog_requests).await;
                catalog_completed.fetch_add(1, Ordering::Relaxed);
                envelope.map(|envelope| (name, envelope))
            }
        }))
        .await?
        .into_iter()
        .collect::<HashMap<_, _>>();

        let mut selections = (0..package_count).map(|_| None).collect::<Vec<Option<CatalogSelection>>>();
        let mut version_requests = Vec::new();
        for (index, reference) in references.iter().enumerate() {
            let catalog = catalog_envelopes
                .get(reference.name())
                .expect("every reference name has a catalog request");
            let Some(crate_data) = catalog.data().cloned() else {
                catalog_total.fetch_sub(1, Ordering::Relaxed);
                selections[index] = Some(CatalogSelection::Missing(Box::new(missing_crate(
                    reference,
                    ProviderResult::CrateNotFound,
                ))));
                continue;
            };

            let version = match reference.version_arc() {
                Some(version) => version,
                None => Arc::new(
                    Version::parse(&crate_data.latest_version)
                        .into_app_err_with(|| format!("parsing latest version for crate '{}'", reference.name()))?,
                ),
            };
            let spec = CrateSpec::from_arcs(reference.name_arc(), Arc::clone(&version));
            version_requests.push((index, reference.clone(), crate_data, version, spec));
        }

        let version_envelopes = try_join_all(version_requests.into_iter().map(|(index, reference, crate_data, version, spec)| {
            let catalog_completed = Arc::clone(&catalog_completed);
            async move {
                let version_path = version_url_path(reference.name(), &version.to_string());
                let envelope = self.fetch_terminal::<VersionCatalogPayload>(&version_path, stopwatch).await;
                catalog_completed.fetch_add(1, Ordering::Relaxed);
                envelope.map(|envelope| (index, reference, crate_data, version, spec, envelope))
            }
        }))
        .await?;

        for (index, reference, crate_data, version, spec, version_envelope) in version_envelopes {
            selections[index] = Some(match version_envelope {
                StatusEnvelope::Ready { data, .. } => CatalogSelection::Found(Box::new(FoundVersion {
                    reference,
                    crate_data,
                    version_data: data,
                    version,
                    spec,
                })),
                StatusEnvelope::Pending { .. } | StatusEnvelope::Unavailable { .. } => {
                    CatalogSelection::Missing(Box::new(missing_version(spec)))
                }
            });
        }

        Ok(selections
            .into_iter()
            .map(|selection| selection.expect("every reference receives a catalog selection"))
            .collect())
    }

    /// Registers the Catalog stage's resource-count and package-count callback.
    fn set_catalog_progress(&self, package_count: usize, package_count_u64: u64, total: Arc<AtomicU64>, completed: Arc<AtomicU64>) {
        self.progress.set_phase("Catalog");
        self.progress.set_determinate(Box::new(move || {
            let total = total.load(Ordering::Relaxed);
            let completed = completed.load(Ordering::Relaxed);
            (
                total,
                completed,
                format!(
                    "loading catalog facts for {package_count} {} ({completed}/{total} {})",
                    plural(package_count_u64, "package"),
                    plural(total, "resource"),
                ),
            )
        }));
    }

    /// Registers the Collecting stage's resource and pending-analysis callback.
    fn set_dynamic_progress(
        &self,
        version_count: usize,
        version_count_u64: u64,
        dynamic_total: usize,
        completed: Arc<AtomicU64>,
        pending: Arc<AtomicU64>,
    ) {
        self.progress.set_phase("Collecting");
        self.progress.set_determinate(Box::new(move || {
            let total = u64::try_from(dynamic_total).expect("the number of dynamic resources fits in u64");
            let completed = completed.load(Ordering::Relaxed);
            let waiting = pending.load(Ordering::Relaxed);
            let base = format!(
                "loading dynamic facts for {version_count} {} ({completed}/{total} {})",
                plural(version_count_u64, "package"),
                plural(total, "resource"),
            );
            if waiting == 0 {
                (total, completed, base)
            } else {
                (total, completed, format!("{base}, {waiting} waiting for analysis"))
            }
        }));
    }

    /// Loads all version and repository dynamic resources concurrently.
    async fn collect_dynamic(&self, selections: Vec<CatalogSelection>, stopwatch: &Stopwatch) -> Result<Vec<CrateFacts>> {
        let version_count = selections
            .iter()
            .filter(|selection| matches!(selection, CatalogSelection::Found(_)))
            .count();
        let version_count_u64 = u64::try_from(version_count).expect("the number of versions fits in u64");
        let repositories: Vec<RepoSpec> = selections
            .iter()
            .filter_map(CatalogSelection::found)
            .filter_map(|found| found.version_data.repo_spec.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        // Every found version contributes code and docs, while each unique repository
        // contributes git, hosting, and coverage.
        let dynamic_total = 2_usize
            .checked_mul(version_count)
            .and_then(|versions| {
                3_usize
                    .checked_mul(repositories.len())
                    .and_then(|repositories| versions.checked_add(repositories))
            })
            .expect("the number of dynamic requests fits in usize");
        let dynamic_completed = Arc::new(AtomicU64::new(0));
        let pending = Arc::new(AtomicU64::new(0));
        self.set_dynamic_progress(
            version_count,
            version_count_u64,
            dynamic_total,
            Arc::clone(&dynamic_completed),
            Arc::clone(&pending),
        );

        let found_indices = selections
            .iter()
            .enumerate()
            .filter_map(|(index, selection)| selection.found().map(|found| (index, found)))
            .collect::<Vec<_>>();
        let code_requests = try_join_all(found_indices.iter().map(|(index, found)| {
            let completed = Arc::clone(&dynamic_completed);
            let pending = Arc::clone(&pending);
            async move {
                let version = found.version.to_string();
                let path = code_url_path(found.reference.name(), &version);
                self.fetch_dynamic::<CodePayload>(&path, stopwatch, &completed, &pending)
                    .await
                    .map(|envelope| (*index, envelope))
            }
        }));
        let docs_requests = try_join_all(found_indices.iter().map(|(index, found)| {
            let completed = Arc::clone(&dynamic_completed);
            let pending = Arc::clone(&pending);
            async move {
                let version = found.version.to_string();
                let path = docs_url_path(found.reference.name(), &version);
                self.fetch_dynamic::<DocsPayload>(&path, stopwatch, &completed, &pending)
                    .await
                    .map(|envelope| (*index, envelope))
            }
        }));
        let repository_requests = try_join_all(repositories.into_iter().map(|repo| {
            let dynamic_completed = Arc::clone(&dynamic_completed);
            let pending = Arc::clone(&pending);
            async move {
                self.repository_facts(&repo, stopwatch, &dynamic_completed, &pending)
                    .await
                    .map(|facts| (repo, facts))
            }
        }));

        let (code_results, docs_results, repository_results) = tokio::try_join!(code_requests, docs_requests, repository_requests)?;
        let mut code_results = code_results.into_iter().collect::<HashMap<_, _>>();
        let mut docs_results = docs_results.into_iter().collect::<HashMap<_, _>>();
        let repository_results = repository_results.into_iter().collect::<HashMap<_, _>>();
        let facts = selections
            .into_iter()
            .enumerate()
            .map(|(index, selection)| match selection {
                CatalogSelection::Missing(facts) => Ok(*facts),
                CatalogSelection::Found(found) => {
                    let code_result = code_results.remove(&index).expect("every found version has a code request");
                    let docs_result = docs_results.remove(&index).expect("every found version has a docs request");
                    Self::assemble_facts(*found, &code_result, &docs_result, &repository_results)
                }
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(facts)
    }

    /// Combines catalog and dynamic results into the report model for one target.
    fn assemble_facts(
        found: FoundVersion,
        code_result: &StatusEnvelope<CodePayload>,
        docs_result: &StatusEnvelope<DocsPayload>,
        repository_results: &HashMap<RepoSpec, RepositoryFacts>,
    ) -> Result<CrateFacts> {
        let FoundVersion {
            reference,
            crate_data,
            version_data,
            version,
            spec,
        } = found;
        let repo_facts = version_data.repo_spec.as_ref().and_then(|repo| repository_results.get(repo));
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

    /// Fetches and converts the three dynamic fact resources for one repository.
    async fn repository_facts(
        &self,
        repo: &RepoSpec,
        stopwatch: &Stopwatch,
        completed: &AtomicU64,
        pending: &AtomicU64,
    ) -> Result<RepositoryFacts> {
        let git_path = git_url_path(repo);
        let hosting_path = hosting_url_path(repo);
        let coverage_path = coverage_url_path(repo);
        let (git, hosting, coverage) = tokio::try_join!(
            self.fetch_dynamic::<GitPayload>(&git_path, stopwatch, completed, pending),
            self.fetch_dynamic::<HostingPayload>(&hosting_path, stopwatch, completed, pending),
            self.fetch_dynamic::<CoveragePayload>(&coverage_path, stopwatch, completed, pending),
        )?;

        Ok(RepositoryFacts {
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
                    hosting_data_from_payload_at(payload, &self.bug_labels, timestamp(payload.collected_at, "hosting collected_at")?)
                })
                .transpose()?
                .map_or_else(unavailable, ProviderResult::Found),
            coverage: coverage
                .data()
                .map(|payload| CoverageData {
                    code_coverage_percentage: payload.code_coverage_percentage,
                })
                .map_or_else(unavailable, ProviderResult::Found),
        })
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

    async fn fetch_dynamic<T>(
        &self,
        path: &str,
        stopwatch: &Stopwatch,
        completed: &AtomicU64,
        pending: &AtomicU64,
    ) -> Result<StatusEnvelope<T>>
    where
        T: serde::de::DeserializeOwned,
    {
        let envelope = self.fetch_with_polling(path, stopwatch, true, Some(pending)).await?;
        completed.fetch_add(1, Ordering::Relaxed);
        Ok(envelope)
    }

    async fn fetch_terminal<T>(&self, path: &str, stopwatch: &Stopwatch) -> Result<StatusEnvelope<T>>
    where
        T: serde::de::DeserializeOwned,
    {
        self.fetch_with_polling(path, stopwatch, false, None).await
    }

    async fn fetch_with_polling<T>(
        &self,
        path: &str,
        stopwatch: &Stopwatch,
        poll_pending: bool,
        pending: Option<&AtomicU64>,
    ) -> Result<StatusEnvelope<T>>
    where
        T: serde::de::DeserializeOwned,
    {
        let url = self
            .backend_url
            .join(path)
            .into_app_err_with(|| format!("building Fact Service URL for '{path}'"))?;
        let mut pending_guard = None;
        loop {
            let request = self
                .http
                .request(fetch::Method::GET, url.as_str())
                .header(ACCEPT.as_str(), "application/json")
                .fetch();
            let response = match self.remaining_timeout(stopwatch)? {
                Some(remaining) => request
                    .timeout(&self.clock, remaining)
                    .await
                    .map_err(|cause| app_err!("Fact Service retrieval timed out for '{url}': {cause}"))?
                    .into_app_err_with(|| format!("requesting Fact Service URL '{url}'"))?,
                None => request.await.into_app_err_with(|| format!("requesting Fact Service URL '{url}'"))?,
            };
            if response.status() != fetch::StatusCode::OK {
                return Err(app_err!("Fact Service URL '{url}' returned HTTP {}", response.status().as_u16()));
            }
            let body = response.into_body().into_bytes();
            let bytes = match self.remaining_timeout(stopwatch)? {
                Some(remaining) => body
                    .timeout(&self.clock, remaining)
                    .await
                    .map_err(|cause| app_err!("Fact Service response timed out for '{url}': {cause}"))?
                    .into_app_err_with(|| format!("reading Fact Service response from '{url}'"))?,
                None => body
                    .await
                    .into_app_err_with(|| format!("reading Fact Service response from '{url}'"))?,
            }
            .to_bytes();
            let envelope: StatusEnvelope<T> =
                serde_json::from_slice(&bytes).into_app_err_with(|| format!("decoding Fact Service response from '{url}'"))?;
            if let StatusEnvelope::Pending { retry_after_seconds, .. } = envelope {
                if !poll_pending {
                    return Err(app_err!("catalog Fact Service URL '{url}' returned an invalid pending response"));
                }
                if pending_guard.is_none() {
                    pending_guard = pending.map(PendingRequest::new);
                }
                let retry_after = Duration::from_secs(u64::from(retry_after_seconds)).clamp(POLL_INTERVAL_MIN, POLL_INTERVAL_MAX);
                if let Some(remaining) = self.remaining_timeout(stopwatch)?
                    && retry_after >= remaining
                {
                    return self.timeout_error();
                }
                self.clock.delay(retry_after).await;
            } else {
                return Ok(envelope);
            }
        }
    }

    fn remaining_timeout(&self, stopwatch: &Stopwatch) -> Result<Option<Duration>> {
        match self.wait_timeout {
            None => Ok(None),
            Some(limit) => limit.checked_sub(stopwatch.elapsed()).map(Some).ok_or_else(|| {
                app_err!(
                    "Fact Service retrieval timed out after {} seconds while waiting for pending data",
                    limit.as_secs()
                )
            }),
        }
    }

    fn timeout_error<T>(&self) -> Result<T> {
        let limit = self
            .wait_timeout
            .expect("a timeout error is only created when a timeout is configured");
        Err(app_err!(
            "Fact Service retrieval timed out after {} seconds while waiting for pending data",
            limit.as_secs()
        ))
    }
}

/// Preserves progress cleanup for every return path from a collection operation.
struct ProgressCompletion<'a> {
    progress: &'a dyn Progress,
}

impl<'a> ProgressCompletion<'a> {
    /// Starts progress cleanup without changing the reporter's phase.
    fn new(progress: &'a dyn Progress) -> Self {
        Self { progress }
    }
}

impl Drop for ProgressCompletion<'_> {
    fn drop(&mut self) {
        self.progress.done();
    }
}

/// A counter that represents one request whose pending state is still active.
struct PendingRequest<'a> {
    pending: &'a AtomicU64,
}

impl<'a> PendingRequest<'a> {
    /// Marks a request as pending until this guard leaves the polling loop.
    fn new(pending: &'a AtomicU64) -> Self {
        pending.fetch_add(1, Ordering::Relaxed);
        Self { pending }
    }
}

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        self.pending.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Carries a catalog-stage result to final ordered assembly.
enum CatalogSelection {
    Missing(Box<CrateFacts>),
    Found(Box<FoundVersion>),
}

impl CatalogSelection {
    /// Borrows the version data when this selection found an existing version.
    fn found(&self) -> Option<&FoundVersion> {
        match self {
            Self::Missing(_) => None,
            Self::Found(found) => Some(found),
        }
    }

    /// Extracts the terminal missing result used before dynamic collection starts.
    fn into_facts(self) -> CrateFacts {
        match self {
            Self::Missing(facts) => *facts,
            Self::Found(_) => {
                unreachable!("only missing results return before the dynamic stage")
            }
        }
    }
}

/// Contains the catalog payloads needed to issue and assemble dynamic requests.
struct FoundVersion {
    reference: CrateRef,
    crate_data: CrateCatalogPayload,
    version_data: VersionCatalogPayload,
    version: Arc<Version>,
    spec: CrateSpec,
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
    ProviderResult::Unavailable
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

/// Chooses the singular or suffixed plural form for progress text.
fn plural(count: u64, singular: &str) -> String {
    if count == 1 { singular.to_owned() } else { format!("{singular}s") }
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
