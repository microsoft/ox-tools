// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use cargo_aprz_protocol::{HostingIssuePayload, HostingPayload, HostingPullRequestPayload, RepoSpec};
use jiff::Timestamp;
use ohno::{IntoAppError, app_err};
use serde::Deserialize;
use tokio::sync::Mutex;
use url::Url;

use crate::storage::FactStore;
use crate::workers::providers::{ProviderClient, ProviderConfig, bounded_body, endpoint};

const PAGE_SIZE: u32 = 100;
const MAX_RECORDS: usize = 1_000;
const WINDOW_DAYS: i64 = 365 * 10;
const RESPONSE_LIMIT: u64 = 8 * 1024 * 1024;

/// Collects compact issue and pull-request records for one supported forge.
///
/// # Errors
///
/// Returns an error when the forge is unsupported or an API response cannot be processed.
pub async fn collect(
    client: &ProviderClient,
    config: &ProviderConfig,
    store: Option<&FactStore>,
    target_key: &str,
    now_secs: i64,
) -> Result<HostingPayload, ohno::AppError> {
    let repo = RepoSpec::parse(&Url::parse(target_key).into_app_err("parsing repository target key")?)
        .into_app_err("validating repository target key")?;
    let (base, subscribers_field, is_github) = match repo.host() {
        "github.com" => (&config.github_base_url, "subscribers_count", true),
        "codeberg.org" => (&config.codeberg_base_url, "watchers_count", false),
        host => return Err(app_err!("unsupported hosting provider {host}")),
    };
    let root = format!("repos/{}/{}", repo.owner(), repo.repo());
    let repository_url = endpoint(base, &root)?;
    let github_pace = is_github.then_some(config.github_unauthenticated_pace);
    let repository = request_json::<Repository>(client, store, repository_url, github_pace).await?.value;

    let since = Timestamp::from_second(now_secs.saturating_sub(WINDOW_DAYS * 86_400))
        .into_app_err("constructing hosting updated_since timestamp")?
        .to_string();
    let raw = collect_issues(client, store, base, &root, &since, is_github, github_pace).await?;

    let mut label_table = Vec::new();
    let mut labels = HashMap::new();
    let mut issues = Vec::new();
    let mut pull_requests = Vec::new();
    for record in raw {
        let created_at = parse_api_timestamp(&record.created_at)?;
        let closed_at = record.closed_at.as_deref().map(parse_api_timestamp).transpose()?;
        let open = record.state == IssueState::Open;
        if record.pull_request.is_some() {
            pull_requests.push(HostingPullRequestPayload {
                c: created_at,
                x: closed_at,
                m: record
                    .pull_request
                    .and_then(|pull| pull.merged_at)
                    .as_deref()
                    .map(parse_api_timestamp)
                    .transpose()?,
                o: open,
            });
        } else {
            let mut indexes = Vec::with_capacity(record.labels.len());
            for label in record.labels {
                let index = if let Some(index) = labels.get(&label.name) {
                    *index
                } else {
                    let index = label_table.len();
                    label_table.push(label.name.clone());
                    _ = labels.insert(label.name, index);
                    index
                };
                indexes.push(index);
            }
            issues.push(HostingIssuePayload {
                c: created_at,
                x: closed_at,
                o: open,
                l: indexes,
            });
        }
    }

    let subscribers = match subscribers_field {
        "watchers_count" => repository.watchers_count,
        _ => repository.subscribers_count,
    }
    .filter(|count| *count >= 0)
    .unwrap_or_default()
    .try_into()
    .unwrap_or_default();
    Ok(HostingPayload {
        collected_at: now_secs,
        stars: u64::from(repository.stargazers_count.or(repository.stars_count).unwrap_or_default()),
        forks: u64::from(repository.forks_count.unwrap_or_default()),
        subscribers,
        label_table,
        issues,
        pull_requests,
    })
}

async fn collect_issues(
    client: &ProviderClient,
    store: Option<&FactStore>,
    base: &Url,
    root: &str,
    since: &str,
    is_github: bool,
    github_pace: Option<Duration>,
) -> Result<Vec<Issue>, ohno::AppError> {
    let mut raw = Vec::new();
    let mut page = 1_u32;
    let mut issues_url = endpoint(base, &format!("{root}/issues"))?;
    {
        let mut query = issues_url.query_pairs_mut();
        query.append_pair("state", "all").append_pair("since", since);
        if is_github {
            query.append_pair("per_page", &PAGE_SIZE.to_string()).append_pair("page", "1");
        } else {
            query.append_pair("limit", &PAGE_SIZE.to_string());
        }
    }
    while raw.len() < MAX_RECORDS {
        let response = request_json::<Vec<Issue>>(client, store, issues_url, github_pace).await?;
        let records = response.value;
        let count = records.len();
        raw.extend(records.into_iter().take(MAX_RECORDS - raw.len()));
        if raw.len() == MAX_RECORDS || count == 0 {
            break;
        }
        if is_github {
            if count < PAGE_SIZE as usize {
                break;
            }
            page += 1;
            issues_url = endpoint(base, &format!("{root}/issues"))?;
            issues_url
                .query_pairs_mut()
                .append_pair("state", "all")
                .append_pair("since", since)
                .append_pair("per_page", &PAGE_SIZE.to_string())
                .append_pair("page", &page.to_string());
        } else {
            let Some(next) = response.next else {
                break;
            };
            issues_url = next;
        }
    }
    Ok(raw)
}

async fn request_json<T>(
    client: &ProviderClient,
    store: Option<&FactStore>,
    url: Url,
    github_pace: Option<Duration>,
) -> Result<HostingResponse<T>, ohno::AppError>
where
    T: serde::de::DeserializeOwned,
{
    if let Some(pace) = github_pace {
        pace_github_request(pace).await;
    }
    let request_url = url.clone();
    let response = client.get(url, "application/vnd.github+json, application/json").await?;
    let next = response
        .headers()
        .get("link")
        .and_then(|header| header.to_str().ok())
        .and_then(|header| parse_next_link(header, &request_url));
    if response.status() != fetch::StatusCode::OK
        && let Some(pace) = github_pace
    {
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|header| header.to_str().ok())
            .and_then(parse_retry_after);
        let reset_delay = response
            .headers()
            .get("x-ratelimit-reset")
            .and_then(|header| header.to_str().ok())
            .and_then(|value| value.parse::<i64>().ok())
            .map(|reset_at| Duration::from_secs(reset_at.saturating_sub(Timestamp::now().as_second()).max(0).cast_unsigned()));
        delay_next_github_request(pace, retry_after.into_iter().chain(reset_delay).max().unwrap_or_default()).await;
    }
    if let (Some(remaining), Some(reset), Some(store)) = (
        response
            .headers()
            .get("x-ratelimit-remaining")
            .and_then(|header| header.to_str().ok())
            .and_then(|value| value.parse::<i64>().ok()),
        response
            .headers()
            .get("x-ratelimit-reset")
            .and_then(|header| header.to_str().ok())
            .and_then(|value| value.parse::<i64>().ok()),
        store,
    ) {
        store.update_github_quota(remaining, reset).await?;
    }
    let body = bounded_body(response, RESPONSE_LIMIT, "hosting API request").await?;
    Ok(HostingResponse {
        value: serde_json::from_slice(&body).into_app_err("parsing hosting API JSON")?,
        next,
    })
}

/// One decoded hosting page and its server-provided next page.
struct HostingResponse<T> {
    value: T,
    next: Option<Url>,
}

async fn pace_github_request(pace: Duration) {
    if pace.is_zero() {
        return;
    }
    let now = tokio::time::Instant::now();
    let mut state = github_pacer().lock().await;
    let allowed = state.next_allowed.max(now);
    // Reserve the slot before releasing the lock so concurrent requests cannot collapse onto one interval.
    state.next_allowed = allowed + pace;
    drop(state);
    tokio::time::sleep_until(allowed).await;
}

async fn delay_next_github_request(pace: Duration, delay: Duration) {
    if pace.is_zero() || delay.is_zero() {
        return;
    }
    let mut state = github_pacer().lock().await;
    state.next_allowed = state.next_allowed.max(tokio::time::Instant::now() + delay);
}

fn github_pacer() -> &'static Arc<Mutex<GitHubPaceState>> {
    static PACER: OnceLock<Arc<Mutex<GitHubPaceState>>> = OnceLock::new();
    PACER.get_or_init(|| {
        Arc::new(Mutex::new(GitHubPaceState {
            next_allowed: tokio::time::Instant::now(),
        }))
    })
}

fn parse_next_link(header: &str, request_url: &Url) -> Option<Url> {
    header.split(',').find_map(|link| {
        let (url, parameters) = link.trim().split_once('>')?;
        let url = url.strip_prefix('<')?;
        let has_next_relation = parameters.split(';').skip(1).any(|parameter| parameter.trim() == "rel=\"next\"");
        has_next_relation
            .then(|| Url::parse(url).or_else(|_| request_url.join(url)).ok())
            .flatten()
    })
}

fn parse_retry_after(value: &str) -> Option<Duration> {
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let retry_at = jiff::fmt::rfc2822::DateTimeParser::new().parse_timestamp(value).ok()?;
    Some(Duration::from_secs(
        retry_at
            .as_second()
            .saturating_sub(Timestamp::now().as_second())
            .max(0)
            .cast_unsigned(),
    ))
}

/// Serializes GitHub requests and records their next allowed start time.
struct GitHubPaceState {
    next_allowed: tokio::time::Instant,
}

#[derive(Deserialize)]
#[expect(
    clippy::struct_field_names,
    reason = "these names mirror the two forge APIs for direct deserialization"
)]
struct Repository {
    stargazers_count: Option<u32>,
    stars_count: Option<u32>,
    forks_count: Option<u32>,
    subscribers_count: Option<i64>,
    watchers_count: Option<i64>,
}

#[derive(Deserialize)]
struct Issue {
    created_at: String,
    closed_at: Option<String>,
    state: IssueState,
    #[serde(default)]
    pull_request: Option<PullRequestMarker>,
    #[serde(default)]
    labels: Vec<Label>,
}

#[derive(Deserialize)]
struct PullRequestMarker {
    #[serde(default)]
    merged_at: Option<String>,
}

#[derive(Deserialize)]
struct Label {
    name: String,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum IssueState {
    Open,
    Closed,
}

fn parse_api_timestamp(value: &str) -> Result<i64, ohno::AppError> {
    value
        .parse::<Timestamp>()
        .map(Timestamp::as_second)
        .into_app_err_with(|| format!("parsing hosting API timestamp {value:?}"))
}
