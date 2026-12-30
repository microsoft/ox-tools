// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;

use axum::extract::{MatchedPath, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use cargo_aprz_protocol::{
    ArtifactEnvelope, ArtifactKind, CodePayload, CoveragePayload, DocsPayload, GitPayload, HostingPayload, RepoSpec, Status,
    StatusEnvelope, artifact_blob_path,
};
use jiff::Timestamp;
use observed::enrichment::EnrichFutureExt;
use ohno::{IntoAppError, app_err};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tick::Clock;
use tokio::sync::{Mutex, RwLock};
use tower_http::compression::CompressionLayer;

use crate::ingest::CatalogIndex;
use crate::storage::{CatalogManifest, ClaimOutcome, FactStore, JobMessage};
use crate::telemetry::{CorrelationContext, Operation, emit_api_request, emit_operation, new_correlation_id, sink};

// These edge lifetimes are deliberately independent from Origin artifact expiry.
const CATALOG_MAX_AGE: u32 = 60 * 60;
const WORKER_MAX_AGE: u32 = 24 * 60 * 60;
const PENDING_MAX_AGE: u32 = 30;
const UNAVAILABLE_MAX_AGE: u32 = 5 * 60;
const REFRESH_INTERVAL_SECS: i64 = 7 * 24 * 60 * 60;
const CLAIM_TTL_SECS: i64 = 15 * 60;
// A bounded retry prevents a continuously changing manifest from delaying requests forever.
const MAX_CATALOG_RELOAD_ATTEMPTS: usize = 3;

/// Records the application availability represented by one JSON response.
#[derive(Clone, Copy, Debug)]
struct ArtifactStatus(
    /// Stable status label copied from the serialized envelope for request telemetry.
    &'static str,
);

#[derive(Clone, Debug)]
struct CorrelationId(String);

/// Shared service state for one Axum Origin.
#[derive(Clone, Debug)]
struct OriginState {
    /// Durable source for Catalog and worker payloads.
    store: FactStore,
    /// Cached validated Catalog selected by the active manifest.
    index: Arc<RwLock<Option<Arc<CatalogIndex>>>>,
    /// Serializes manifest re-check, snapshot load, and cache replacement.
    reload_lock: Arc<Mutex<()>>,
    /// Time source used for worker activity, expiry, and claims.
    clock: Clock,
    /// Azure Front Door identifier accepted for requests to protected routes.
    expected_afd_id: Option<Arc<str>>,
    /// Publishes that the initial Catalog load completed and its state is ready for traffic.
    ready: Arc<AtomicBool>,
}

impl OriginState {
    /// Constructs Origin state and loads its active Catalog Generation.
    pub(crate) async fn new(store: FactStore) -> Result<Self, ohno::AppError> {
        Self::new_with_clock_and_afd_id(store, Clock::new_tokio(), None).await
    }

    /// Constructs Origin state with an explicitly controlled clock.
    async fn new_with_clock(store: FactStore, clock: Clock) -> Result<Self, ohno::AppError> {
        Self::new_with_clock_and_afd_id(store, clock, None).await
    }

    /// Constructs Origin state with an explicitly controlled clock and origin lock.
    async fn new_with_clock_and_afd_id(store: FactStore, clock: Clock, expected_afd_id: Option<Arc<str>>) -> Result<Self, ohno::AppError> {
        store.ensure_schema().await?;
        let state = Self::new_lazy(store, clock, expected_afd_id);
        state.reload().await?;
        // Release publishes the initialized index and Storage schema to probes that acquire this flag.
        state.ready.store(true, Ordering::Release);
        Ok(state)
    }

    /// Constructs Origin state without waiting for its initial Catalog load.
    fn new_lazy(store: FactStore, clock: Clock, expected_afd_id: Option<Arc<str>>) -> Self {
        Self {
            store,
            index: Arc::new(RwLock::new(None)),
            reload_lock: Arc::new(Mutex::new(())),
            clock,
            expected_afd_id,
            ready: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Reloads the active Catalog regardless of the cached generation identity.
    pub async fn reload(&self) -> Result<(), ohno::AppError> {
        let guard = Arc::clone(&self.reload_lock).lock_owned().await;
        tokio::spawn({
            let state = self.clone();
            async move {
                let _guard = guard;
                let next = state.load_latest_index().await?;
                *state.index.write().await = next;
                Ok::<(), ohno::AppError>(())
            }
        })
        .await
        .into_app_err("joining Catalog reload")??;
        Ok(())
    }

    async fn current_index(&self) -> Result<Option<Arc<CatalogIndex>>, ohno::AppError> {
        let manifest = self.store.read_active_manifest().await?;
        let cached = self.index.read().await.clone();
        if Self::matches_manifest(cached.as_deref(), manifest.as_ref()) {
            return Ok(cached);
        }
        if cached.is_some() {
            self.trigger_background_reload();
            return Ok(cached);
        }

        let guard = Arc::clone(&self.reload_lock).lock_owned().await;
        tokio::spawn({
            let state = self.clone();
            async move {
                let _guard = guard;
                state.refresh_cached_index().await
            }
        })
        .await
        .into_app_err("joining Catalog reload")??;
        Ok(self.index.read().await.clone())
    }

    /// Starts a deduplicated reload when request handling can keep serving its cache.
    fn trigger_background_reload(&self) {
        let Ok(guard) = Arc::clone(&self.reload_lock).try_lock_owned() else {
            return;
        };
        let transfer = sink().transfer_context();
        tokio::spawn(
            {
                let state = self.clone();
                async move {
                    let _guard = guard;
                    if let Err(error) = state.refresh_cached_index().await {
                        let message = error.to_string();
                        emit_operation(
                            &sink(),
                            Operation {
                                operation: "catalog_background_reload",
                                outcome: "failed",
                                error_kind: Some("catalog"),
                                error: Some(&message),
                                ..Operation::default()
                            },
                            true,
                        );
                    }
                }
            }
            .attach(transfer),
        );
    }

    /// Re-checks the manifest and atomically replaces a stale cached catalog.
    async fn refresh_cached_index(&self) -> Result<(), ohno::AppError> {
        let manifest = self.store.read_active_manifest().await?;
        let cached = self.index.read().await.clone();
        if Self::matches_manifest(cached.as_deref(), manifest.as_ref()) {
            return Ok(());
        }
        let next = self.load_latest_index().await?;
        *self.index.write().await = next;
        Ok(())
    }

    async fn load_latest_index(&self) -> Result<Option<Arc<CatalogIndex>>, ohno::AppError> {
        for _ in 0..MAX_CATALOG_RELOAD_ATTEMPTS {
            let manifest = self.store.read_active_manifest().await?;
            let next = match manifest.as_ref() {
                Some(manifest) => Some(Arc::new(CatalogIndex::load(&self.store, manifest).await?)),
                None => None,
            };
            if self.store.read_active_manifest().await? == manifest {
                return Ok(next);
            }
        }
        Err(app_err!("catalog manifest changed repeatedly while loading"))
    }

    fn matches_manifest(index: Option<&CatalogIndex>, manifest: Option<&CatalogManifest>) -> bool {
        match (index, manifest) {
            (None, None) => true,
            (Some(index), Some(manifest)) => {
                index.generation_id() == manifest.generation_id && index.published_at() == manifest.published_at
            }
            _ => false,
        }
    }
}

/// Explicit control for tests that publish a Catalog outside Origin requests.
#[derive(Clone, Debug)]
pub struct CatalogReload {
    state: OriginState,
}

impl CatalogReload {
    /// Reloads the active Catalog and replaces the cached index.
    ///
    /// # Errors
    ///
    /// Returns an error when Storage or catalog snapshot validation fails.
    pub async fn reload(&self) -> Result<(), ohno::AppError> {
        self.state.reload().await
    }

    /// Refreshes the active Catalog without making a request wait for periodic work.
    pub(crate) async fn refresh_if_changed(&self) {
        let _guard = Arc::clone(&self.state.reload_lock).lock_owned().await;
        if let Err(error) = self.state.refresh_cached_index().await {
            let message = error.to_string();
            emit_operation(
                &sink(),
                Operation {
                    operation: "catalog_periodic_reload",
                    outcome: "failed",
                    error_kind: Some("catalog"),
                    error: Some(&message),
                    ..Operation::default()
                },
                true,
            );
        }
    }

    /// Ensures Storage resources before loading the initial Catalog.
    pub(crate) async fn initialize(&self) -> Result<(), ohno::AppError> {
        let _reload = self.state.reload_lock.lock().await;
        self.state.store.ensure_schema().await?;
        let next = self.state.load_latest_index().await?;
        *self.state.index.write().await = next;
        // Release publishes the initialized index and Storage schema to probes that acquire this flag.
        self.state.ready.store(true, Ordering::Release);
        Ok(())
    }
}

/// Builds the complete public Origin router backed by one storage domain client.
///
/// # Errors
///
/// Returns an error when initial Storage or catalog loading fails.
pub async fn api_router(store: FactStore) -> Result<Router, ohno::AppError> {
    let (router, _) = api_router_with_reload(store).await?;
    Ok(router)
}

/// Builds an Origin with an explicitly controlled clock.
///
/// # Errors
///
/// Returns an error when initial Storage or catalog loading fails.
pub async fn api_router_with_clock(store: FactStore, clock: Clock) -> Result<Router, ohno::AppError> {
    let state = OriginState::new_with_clock(store, clock).await?;
    Ok(router(state))
}

/// Builds an Origin that enforces a configured Azure Front Door identifier.
///
/// # Errors
///
/// Returns an error when initial Storage or catalog loading fails.
pub async fn api_router_with_afd_id(store: FactStore, expected_afd_id: Option<String>) -> Result<Router, ohno::AppError> {
    let expected_afd_id = normalized_afd_id(expected_afd_id.as_deref());
    let state = OriginState::new_with_clock_and_afd_id(store, Clock::new_tokio(), expected_afd_id).await?;
    Ok(router(state))
}

/// Builds an Origin and returns an explicit Catalog reload handle for tests.
///
/// # Errors
///
/// Returns an error when initial Storage or catalog loading fails.
pub async fn api_router_with_reload(store: FactStore) -> Result<(Router, CatalogReload), ohno::AppError> {
    let state = OriginState::new(store).await?;
    let router = router(state.clone());
    Ok((router, CatalogReload { state }))
}

/// Builds an Origin whose first Catalog load runs after serving starts.
pub(crate) fn api_router_lazy(store: FactStore, expected_afd_id: Option<Arc<str>>) -> (Router, CatalogReload) {
    let state = OriginState::new_lazy(store, Clock::new_tokio(), expected_afd_id);
    let router = router(state.clone());
    (router, CatalogReload { state })
}

fn router(state: OriginState) -> Router {
    Router::new()
        .route("/v1/crates/{name}", get(crate_catalog))
        .route("/v1/crates/{name}/{version}", get(version_catalog))
        .route("/v1/crates/{name}/{version}/code", get(code))
        .route("/v1/crates/{name}/{version}/docs", get(docs))
        .route("/v1/repos/{host}/{owner}/{repo}/git", get(git))
        .route("/v1/repos/{host}/{owner}/{repo}/hosting", get(hosting))
        .route("/v1/repos/{host}/{owner}/{repo}/coverage", get(coverage))
        .route("/health", get(health))
        .route("/healthz", get(health))
        .route("/readyz", get(ready))
        .layer(CompressionLayer::new().br(true).gzip(true))
        .layer(from_fn_with_state(state.clone(), enforce_afd_id))
        .layer(from_fn(log_request))
        .with_state(state)
}

/// Rejects requests that do not carry the identifier configured for Front Door.
async fn enforce_afd_id(State(state): State<OriginState>, request: Request, next: Next) -> Response {
    let Some(expected) = state.expected_afd_id.as_deref() else {
        return next.run(request).await;
    };
    if matches!(request.uri().path(), "/healthz" | "/readyz") {
        return next.run(request).await;
    }
    let actual = request.headers().get("x-azure-fdid").and_then(|value| value.to_str().ok());
    if actual != Some(expected) {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(request).await
}

/// Normalizes empty Front Door identifiers into an unconfigured origin lock.
pub(crate) fn normalized_afd_id(value: Option<&str>) -> Option<Arc<str>> {
    value.map(str::trim).filter(|value| !value.is_empty()).map(Arc::from)
}

/// Logs completed public requests while keeping successful probes at debug level.
async fn log_request(mut request: Request, next: Next) -> Response {
    let correlation_id = new_correlation_id();
    request.extensions_mut().insert(CorrelationId(correlation_id.clone()));
    let method = request.method().clone();
    let path = request
        .extensions()
        .get::<MatchedPath>()
        .map_or("unmatched", MatchedPath::as_str)
        .to_owned();
    let stopwatch = Clock::new_tokio().stopwatch();
    let log_sink = sink();
    let mut response = async {
        let response = next.run(request).await;
        let status = response.status();
        let artifact_status = response.extensions().get::<ArtifactStatus>().map_or("none", |status| status.0);
        let duration_ms = u64::try_from(stopwatch.elapsed().as_millis()).unwrap_or(u64::MAX);
        let outcome = if status.is_success() { "completed" } else { "failed" };
        emit_api_request(&log_sink, &path, status.as_u16(), artifact_status, duration_ms, outcome);
        let _ = method;
        response
    }
    .enrich(
        &log_sink,
        CorrelationContext {
            correlation_id: correlation_id.clone(),
        },
    )
    .await;
    response.headers_mut().insert(
        header::HeaderName::from_static("x-correlation-id"),
        HeaderValue::from_str(&correlation_id).expect("a UUID is a valid header value"),
    );
    response
}

async fn crate_catalog(State(state): State<OriginState>, Path(name): Path<String>) -> Response {
    let index = match state.current_index().await {
        Ok(index) => index,
        Err(error) => return internal_error(error),
    };
    let Some(index) = index else {
        return json_response(StatusEnvelope::<()>::unavailable(), UNAVAILABLE_MAX_AGE, None);
    };
    match index.crate_payload(&name) {
        Ok(Some(payload)) => json_response(StatusEnvelope::ready(payload), CATALOG_MAX_AGE, Some(index.published_at())),
        Ok(None) => json_response(StatusEnvelope::<()>::unavailable(), UNAVAILABLE_MAX_AGE, None),
        Err(error) => internal_error(error),
    }
}

async fn version_catalog(State(state): State<OriginState>, Path((name, version)): Path<(String, String)>) -> Response {
    let index = match state.current_index().await {
        Ok(index) => index,
        Err(error) => return internal_error(error),
    };
    let Some(index) = index else {
        return json_response(StatusEnvelope::<()>::unavailable(), UNAVAILABLE_MAX_AGE, None);
    };
    match index.version_payload(&name, &version) {
        Ok(Some(payload)) => json_response(StatusEnvelope::ready(payload), CATALOG_MAX_AGE, Some(index.published_at())),
        Ok(None) => json_response(StatusEnvelope::<()>::unavailable(), UNAVAILABLE_MAX_AGE, None),
        Err(error) => internal_error(error),
    }
}

async fn code(
    State(state): State<OriginState>,
    Path((name, version)): Path<(String, String)>,
    Extension(correlation_id): Extension<CorrelationId>,
) -> Response {
    let index = match state.current_index().await {
        Ok(index) => index,
        Err(error) => return internal_error(error),
    };
    let Some(index) = index else {
        return json_response(StatusEnvelope::<CodePayload>::unavailable(), UNAVAILABLE_MAX_AGE, None);
    };
    if !index.contains_version(&name, &version) {
        return json_response(StatusEnvelope::<CodePayload>::unavailable(), UNAVAILABLE_MAX_AGE, None);
    }
    worker_response::<CodePayload>(
        &state,
        ArtifactKind::Code,
        &format!("{name}@{version}"),
        &name,
        &version,
        None,
        &correlation_id.0,
    )
    .await
}

async fn docs(
    State(state): State<OriginState>,
    Path((name, version)): Path<(String, String)>,
    Extension(correlation_id): Extension<CorrelationId>,
) -> Response {
    let index = match state.current_index().await {
        Ok(index) => index,
        Err(error) => return internal_error(error),
    };
    let Some(index) = index else {
        return json_response(StatusEnvelope::<DocsPayload>::unavailable(), UNAVAILABLE_MAX_AGE, None);
    };
    if !index.contains_version(&name, &version) {
        return json_response(StatusEnvelope::<DocsPayload>::unavailable(), UNAVAILABLE_MAX_AGE, None);
    }
    worker_response::<DocsPayload>(
        &state,
        ArtifactKind::Docs,
        &format!("{name}@{version}"),
        &name,
        &version,
        None,
        &correlation_id.0,
    )
    .await
}

async fn git(
    State(state): State<OriginState>,
    path: Path<(String, String, String)>,
    Extension(correlation_id): Extension<CorrelationId>,
) -> Response {
    repository_worker::<GitPayload>(&state, ArtifactKind::Git, path, &correlation_id.0).await
}

async fn hosting(
    State(state): State<OriginState>,
    path: Path<(String, String, String)>,
    Extension(correlation_id): Extension<CorrelationId>,
) -> Response {
    repository_worker::<HostingPayload>(&state, ArtifactKind::Hosting, path, &correlation_id.0).await
}

async fn coverage(
    State(state): State<OriginState>,
    path: Path<(String, String, String)>,
    Extension(correlation_id): Extension<CorrelationId>,
) -> Response {
    repository_worker::<CoveragePayload>(&state, ArtifactKind::Coverage, path, &correlation_id.0).await
}

async fn repository_worker<T>(
    state: &OriginState,
    kind: ArtifactKind,
    Path((host, owner, repo)): Path<(String, String, String)>,
    correlation_id: &str,
) -> Response
where
    T: DeserializeOwned + Serialize + Send,
{
    let Ok(requested) = RepoSpec::from_parts(host, owner, repo) else {
        return json_response(StatusEnvelope::<T>::unavailable(), UNAVAILABLE_MAX_AGE, None);
    };
    let index = match state.current_index().await {
        Ok(index) => index,
        Err(error) => return internal_error(error),
    };
    let Some(index) = index else {
        return json_response(StatusEnvelope::<T>::unavailable(), UNAVAILABLE_MAX_AGE, None);
    };
    let Some(repo_spec) = index.authorize_repo(&requested).cloned() else {
        return json_response(StatusEnvelope::<T>::unavailable(), UNAVAILABLE_MAX_AGE, None);
    };
    let target_key = repo_spec.to_string();
    let now = match clock_unix_seconds(&state.clock) {
        Ok(now) => now,
        Err(error) => return internal_error(error),
    };
    if let Err(error) = state
        .store
        .record_target_activity(&kind.to_string(), &target_key, now, REFRESH_INTERVAL_SECS)
        .await
    {
        return internal_error(error);
    }
    worker_response::<T>(state, kind, &target_key, "", "", Some(&repo_spec), correlation_id).await
}

async fn worker_response<T>(
    state: &OriginState,
    kind: ArtifactKind,
    target_key: &str,
    crate_name: &str,
    version: &str,
    repo_spec: Option<&RepoSpec>,
    correlation_id: &str,
) -> Response
where
    T: DeserializeOwned + Serialize + Send,
{
    let path = match artifact_blob_path(kind, crate_name, version, repo_spec) {
        Ok(path) => path,
        Err(error) => return internal_error(app_err!("{error}")),
    };
    let artifact = match state.store.read_artifact::<T>(&path).await {
        Ok(artifact) => artifact,
        Err(error) => return internal_error(error),
    };
    let now = match clock_unix_seconds(&state.clock) {
        Ok(now) => now,
        Err(error) => return internal_error(error),
    };
    if let Some(artifact) = artifact {
        match artifact {
            ArtifactEnvelope::Ready { collected_at, data, .. } => {
                return json_response(StatusEnvelope::ready(data), WORKER_MAX_AGE, Some(collected_at));
            }
            ArtifactEnvelope::Unavailable {
                collected_at, expires_at, ..
            } if expires_at > now => {
                return json_response(StatusEnvelope::<T>::unavailable(), UNAVAILABLE_MAX_AGE, Some(collected_at));
            }
            ArtifactEnvelope::Unavailable { .. } => {}
        }
    }
    let token = blake3::hash(format!("{kind}:{target_key}:{now}").as_bytes()).to_hex().to_string();
    let claim = match state
        .store
        .try_acquire_claim(&kind.to_string(), target_key, now, CLAIM_TTL_SECS, &token)
        .await
    {
        Ok(outcome) => outcome,
        Err(error) => return internal_error(error),
    };
    let (claim_created_at, acquired) = match claim {
        ClaimOutcome::Acquired { created_at } => (created_at, true),
        ClaimOutcome::Rejected { created_at } => (created_at, false),
    };
    if acquired
        && let Err(error) = state
            .store
            .enqueue_ondemand(&JobMessage {
                job_kind: kind.to_string(),
                target_key: target_key.to_owned(),
                enqueued_at: now,
                correlation_id: correlation_id.to_owned(),
            })
            .await
    {
        return internal_error(error);
    }
    let retry_after_seconds = pending_retry_after_seconds(now, claim_created_at);
    json_response(StatusEnvelope::<T>::pending(retry_after_seconds), PENDING_MAX_AGE, None)
}

async fn health(State(state): State<OriginState>) -> Response {
    match state.store.read_active_manifest().await {
        Ok(_) => no_store(Json(StatusEnvelope::ready(serde_json::json!({"storage":"reachable"}))).into_response()),
        Err(error) => no_store(internal_error(error)),
    }
}

/// Reports whether the Origin completed initialization and can reach Storage.
async fn ready(State(state): State<OriginState>) -> Response {
    // Acquire observes the Catalog and Storage state published by the readiness Release.
    if !state.ready.load(Ordering::Acquire) {
        return no_store((StatusCode::SERVICE_UNAVAILABLE, Json(StatusEnvelope::<()>::unavailable())).into_response());
    }

    match state.store.read_active_manifest().await {
        Ok(_) => no_store(Json(StatusEnvelope::ready(serde_json::json!({"storage":"reachable","catalog":"loaded"}))).into_response()),
        Err(error) => no_store(operation_error(StatusCode::SERVICE_UNAVAILABLE, error)),
    }
}

fn clock_unix_seconds(clock: &Clock) -> Result<i64, ohno::AppError> {
    let elapsed = clock
        .system_time()
        .duration_since(UNIX_EPOCH)
        .into_app_err("reading Origin clock before Unix epoch")?;
    i64::try_from(elapsed.as_secs()).into_app_err("converting Origin clock to Unix seconds")
}

fn json_response<T: Serialize>(envelope: StatusEnvelope<T>, max_age: u32, last_modified: Option<i64>) -> Response {
    let artifact_status = match envelope.status() {
        Status::Ready => "ready",
        Status::Pending => "pending",
        Status::Unavailable => "unavailable",
    };
    let mut response = Json(envelope).into_response();
    response.extensions_mut().insert(ArtifactStatus(artifact_status));
    set_cache_control(response.headers_mut(), max_age);
    if let Some(timestamp) = last_modified
        && let Ok(timestamp) = Timestamp::from_second(timestamp)
    {
        response.headers_mut().insert(
            header::LAST_MODIFIED,
            HeaderValue::from_str(&timestamp.strftime("%a, %d %b %Y %H:%M:%S GMT").to_string())
                .expect("a formatted HTTP date contains valid header characters"),
        );
    }
    response
}

fn set_cache_control(headers: &mut HeaderMap, max_age: u32) {
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_str(&format!("public, max-age={max_age}")).expect("numeric max-age is a valid header value"),
    );
}

fn internal_error(error: ohno::AppError) -> Response {
    operation_error(StatusCode::INTERNAL_SERVER_ERROR, error)
}

/// Emits the same operation failure telemetry for every server-originated error response.
fn operation_error(status: StatusCode, error: ohno::AppError) -> Response {
    let message = error.to_string();
    emit_operation(
        &sink(),
        Operation {
            operation: "api_internal_error",
            http_status: Some(status.as_u16()),
            outcome: "failed",
            error_kind: Some("api"),
            error: Some(&message),
            ..Operation::default()
        },
        true,
    );
    drop(error);
    (status, message).into_response()
}

/// Prevents infrastructure health results from being reused by edge caches.
fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn pending_retry_after_seconds(now_secs: i64, claim_created_at: i64) -> u32 {
    if claim_created_at <= 0 {
        return PENDING_MAX_AGE;
    }
    u32::try_from(now_secs.saturating_sub(claim_created_at).clamp(30, 600)).expect("the bounded claim age is representable by u32")
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use axum::http::StatusCode;
    use fetch::HttpClient;
    use fetch::tokio::TokioDeps;
    use tick::Clock;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{OriginState, normalized_afd_id, pending_retry_after_seconds, router};
    use crate::ingest::CatalogIndex;
    use crate::storage::{CatalogManifest, FactStore, StorageAuth, StorageEndpoints};

    #[tokio::test]
    async fn cached_index_does_not_wait_for_an_occupied_reload_lock() {
        let server = MockServer::start().await;
        let manifest = CatalogManifest {
            generation_id: "next".to_owned(),
            published_at: 20,
        };
        Mock::given(method("GET"))
            .and(path("/catalog/catalog-manifest.json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("ETag", "\"manifest\"")
                    .set_body_json(&manifest),
            )
            .expect(1)
            .mount(&server)
            .await;
        let endpoint = url::Url::parse(&server.uri()).expect("wiremock URL is valid");
        let endpoints = StorageEndpoints::custom("account", endpoint.clone(), endpoint.clone(), endpoint);
        let auth = StorageAuth::shared_key("account", "development-key").expect("development key is valid");
        let state = OriginState::new_lazy(FactStore::new(endpoints, auth, "catalog"), Clock::new_tokio(), None);
        let cached = Arc::new(CatalogIndex::for_test("current", 10));
        *state.index.write().await = Some(Arc::clone(&cached));
        let reload_guard = Arc::clone(&state.reload_lock).lock_owned().await;

        state.trigger_background_reload();
        let result = tokio::time::timeout(Duration::from_secs(1), state.current_index())
            .await
            .expect("current_index returns without waiting for the held reload lock")
            .expect("the cached Catalog remains readable");

        assert!(Arc::ptr_eq(&cached, &result.expect("a cached Catalog exists")));
        drop(reload_guard);
    }

    #[tokio::test]
    async fn readyz_returns_503_before_initialization_and_200_after() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/catalog/catalog-manifest.json"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        let state = test_state(&server, None);
        let router = router(state.clone());

        assert_eq!(
            request_status(router.clone(), "/readyz", None).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        // Directly publish initialization state to keep this unit test independent of storage schema setup.
        state.ready.store(true, Ordering::Release);
        assert_eq!(request_status(router, "/readyz", None).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn readyz_returns_503_when_storage_fails_after_initialization() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/catalog/catalog-manifest.json"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let state = test_state(&server, None);
        state.ready.store(true, Ordering::Release);

        assert_eq!(
            request_status(router(state), "/readyz", None).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn pending_retry_after_tracks_claim_age_with_a_bounded_fallback() {
        assert_eq!(pending_retry_after_seconds(100, 100), 30);
        assert_eq!(pending_retry_after_seconds(145, 100), 45);
        assert_eq!(pending_retry_after_seconds(800, 100), 600);
        assert_eq!(pending_retry_after_seconds(100, 0), 30);
    }

    #[tokio::test]
    async fn afd_id_configured_matching_header_allows_request() {
        assert_eq!(
            afd_status(normalized_afd_id(Some("expected-id")), "/v1/crates/missing", Some("expected-id")).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn afd_id_configured_mismatched_header_returns_403() {
        assert_eq!(
            afd_status(normalized_afd_id(Some("expected-id")), "/v1/crates/missing", Some("wrong-id")).await,
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn afd_id_configured_missing_header_returns_403() {
        assert_eq!(
            afd_status(normalized_afd_id(Some("expected-id")), "/v1/crates/missing", None).await,
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn afd_id_configured_healthz_bypasses_check() {
        assert_eq!(
            afd_status(normalized_afd_id(Some("expected-id")), "/healthz", None).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn afd_id_configured_readyz_bypasses_check() {
        assert_eq!(
            afd_status(normalized_afd_id(Some("expected-id")), "/readyz", None).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn afd_id_unconfigured_or_empty_passes_through() {
        for expected in [normalized_afd_id(None), normalized_afd_id(Some("  "))] {
            assert_eq!(afd_status(expected, "/v1/crates/missing", None).await, StatusCode::OK);
        }
    }

    async fn afd_status(expected: Option<Arc<str>>, path: &'static str, actual: Option<&str>) -> StatusCode {
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&mock)
            .await;
        let state = test_state(&mock, expected);
        request_status(router(state), path, actual).await
    }

    fn test_state(mock: &MockServer, expected_afd_id: Option<Arc<str>>) -> OriginState {
        let endpoint = url::Url::parse(&mock.uri()).expect("wiremock URL is valid");
        let endpoints = StorageEndpoints::custom("account", endpoint.clone(), endpoint.clone(), endpoint);
        let auth = StorageAuth::shared_key("account", "development-key").expect("development key is valid");
        OriginState::new_lazy(FactStore::new(endpoints, auth, "catalog"), Clock::new_tokio(), expected_afd_id)
    }

    async fn request_status(router: axum::Router, path: &'static str, actual: Option<&str>) -> StatusCode {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("origin test port binds");
        let address = listener.local_addr().expect("origin test address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.expect("origin test serves");
        });
        let client = HttpClient::builder_tokio(TokioDeps::default())
            .tls_options(fetch::tls::TlsOptions::new_rustls())
            .insecure_allow_http()
            .build();
        let request = client.get(format!("http://{address}{path}"));
        let request = if let Some(actual) = actual {
            request.header("X-Azure-FDID", actual)
        } else {
            request
        };
        let response = request.fetch().await.expect("origin test request succeeds");
        let status = response.status();
        server.abort();
        _ = server.await;
        StatusCode::from_u16(status.as_u16()).expect("fetch and Axum status spaces agree")
    }
}
