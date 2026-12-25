// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::HashMap;
use std::time::Duration;

use cargo_aprz_protocol::{HostingIssuePayload, HostingPayload, HostingPullRequestPayload, RepoSpec};
use jiff::Timestamp;
use ohno::{IntoAppError, app_err};
use serde::Deserialize;
use url::Url;

use crate::storage::FactStore;
use crate::workers::providers::{ProviderClient, ProviderConfig, bounded_body, endpoint};

const PAGE_SIZE: u32 = 100;
const MAX_RECORDS: usize = 1_000;
const WINDOW_DAYS: i64 = 365 * 10;
const RESPONSE_LIMIT: u64 = 8 * 1024 * 1024;
/// Fallback delay when rate-limit responses omit usable timing metadata.
///
/// Rate-limit `429` and `403` responses can omit timing headers or contain
/// reset times that already elapsed, so retrying immediately could repeatedly
/// hit the limit.
const DEFAULT_RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(60);

/// Result of collecting one hosting resource.
#[derive(Debug)]
pub enum HostingOutcome {
    /// The provider returned a complete hosting payload.
    Ready(HostingPayload),
    /// The job must resume after the provider rate limit resets.
    RateLimited(Duration),
}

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
) -> Result<HostingOutcome, ohno::AppError> {
    let repo = RepoSpec::parse(&Url::parse(target_key).into_app_err("parsing repository target key")?)
        .into_app_err("validating repository target key")?;
    let (base, subscribers_field, is_github) = match repo.host() {
        "github.com" => (&config.github_base_url, "subscribers_count", true),
        "codeberg.org" => (&config.codeberg_base_url, "watchers_count", false),
        host => return Err(app_err!("unsupported hosting provider {host}")),
    };
    let root = format!("repos/{}/{}", repo.owner(), repo.repo());
    let repository_url = endpoint(base, &root)?;
    let repository = match request_json::<Repository>(client, store, repository_url, is_github).await? {
        HostingRequestOutcome::Ready(response) => response.value,
        HostingRequestOutcome::RateLimited(delay) => return Ok(HostingOutcome::RateLimited(delay)),
    };

    let since = Timestamp::from_second(now_secs.saturating_sub(WINDOW_DAYS * 86_400))
        .into_app_err("constructing hosting updated_since timestamp")?
        .to_string();
    let raw = match collect_issues(client, store, base, &root, &since, is_github).await? {
        HostingRequestOutcome::Ready(raw) => raw,
        HostingRequestOutcome::RateLimited(delay) => return Ok(HostingOutcome::RateLimited(delay)),
    };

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
    Ok(HostingOutcome::Ready(HostingPayload {
        collected_at: now_secs,
        stars: u64::from(repository.stargazers_count.or(repository.stars_count).unwrap_or_default()),
        forks: u64::from(repository.forks_count.unwrap_or_default()),
        subscribers,
        label_table,
        issues,
        pull_requests,
    }))
}

async fn collect_issues(
    client: &ProviderClient,
    store: Option<&FactStore>,
    base: &Url,
    root: &str,
    since: &str,
    is_github: bool,
) -> Result<HostingRequestOutcome<Vec<Issue>>, ohno::AppError> {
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
        let response = match request_json::<Vec<Issue>>(client, store, issues_url, is_github).await? {
            HostingRequestOutcome::Ready(response) => response,
            HostingRequestOutcome::RateLimited(delay) => return Ok(HostingRequestOutcome::RateLimited(delay)),
        };
        let records = response.value;
        let count = records.len();
        raw.extend(records.into_iter().take(MAX_RECORDS - raw.len()));
        tracing::info!(
            repo = root,
            page,
            page_records = count,
            total_records = raw.len(),
            "fetched hosting issues page"
        );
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
    Ok(HostingRequestOutcome::Ready(raw))
}

async fn request_json<T>(
    client: &ProviderClient,
    store: Option<&FactStore>,
    url: Url,
    is_github: bool,
) -> Result<HostingRequestOutcome<HostingResponse<T>>, ohno::AppError>
where
    T: serde::de::DeserializeOwned,
{
    if is_github && let Some(remaining) = client.github_backoff_remaining().await {
        tracing::info!(
            wait_secs = remaining.as_secs(),
            "deferring GitHub hosting job until rate limit reset"
        );
        return Ok(HostingRequestOutcome::RateLimited(remaining));
    }
    let request_url = url.clone();
    let response = if is_github {
        client.get_github(url).await?
    } else {
        client.get(url, "application/vnd.github+json, application/json").await?
    };
    let next = response
        .headers()
        .get("link")
        .and_then(|header| header.to_str().ok())
        .and_then(|header| parse_next_link(header, &request_url));
    let now_secs = Timestamp::now().as_second();
    let remaining = if is_github {
        response
            .headers()
            .get("x-ratelimit-remaining")
            .and_then(|header| header.to_str().ok())
            .and_then(|value| value.parse::<i64>().ok())
    } else {
        None
    };
    let reset_at = if is_github {
        response
            .headers()
            .get("x-ratelimit-reset")
            .and_then(|header| header.to_str().ok())
            .and_then(|value| value.parse::<i64>().ok())
    } else {
        None
    };
    let retry_after = if is_github {
        response
            .headers()
            .get("retry-after")
            .and_then(|header| header.to_str().ok())
            .and_then(|value| parse_retry_after(value, now_secs))
    } else {
        None
    };
    let status = response.status();
    if let (Some(remaining), Some(reset), Some(store)) = (remaining, reset_at, store) {
        store.update_github_quota(remaining, reset).await?;
    }
    let rate_limit_delay = compute_rate_limit_backoff(status, remaining, reset_at, retry_after, now_secs);
    if is_github && let Some(delay) = rate_limit_delay {
        client.extend_github_backoff(delay).await;
        tracing::warn!(
            delay_secs = delay.as_secs(),
            status = status.as_u16(),
            remaining = ?remaining,
            "GitHub rate limit reached; backing off"
        );
    }
    if is_github
        && matches!(status, fetch::StatusCode::TOO_MANY_REQUESTS | fetch::StatusCode::FORBIDDEN)
        && let Some(delay) = rate_limit_delay
    {
        return Ok(HostingRequestOutcome::RateLimited(delay));
    }
    let body = bounded_body(response, RESPONSE_LIMIT, "hosting API request").await?;
    Ok(HostingRequestOutcome::Ready(HostingResponse {
        value: serde_json::from_slice(&body).into_app_err("parsing hosting API JSON")?,
        next,
    }))
}

/// One decoded or rate-limited hosting request result.
enum HostingRequestOutcome<T> {
    /// The request yielded a usable response.
    Ready(T),
    /// The request must be retried after the provider delay.
    RateLimited(Duration),
}

/// One decoded hosting page and its server-provided next page.
struct HostingResponse<T> {
    value: T,
    next: Option<Url>,
}

/// Derives the delay required by GitHub rate-limit response metadata.
fn compute_rate_limit_backoff(
    status: fetch::StatusCode,
    remaining: Option<i64>,
    reset_at: Option<i64>,
    retry_after: Option<Duration>,
    now_secs: i64,
) -> Option<Duration> {
    let is_rate_limited = status == fetch::StatusCode::TOO_MANY_REQUESTS
        || remaining == Some(0)
        || (status == fetch::StatusCode::FORBIDDEN && retry_after.is_some());
    if !is_rate_limited {
        return None;
    }
    let reset_delay = reset_at.map(|reset_at| Duration::from_secs(reset_at.saturating_sub(now_secs).max(0).cast_unsigned()));
    let delay = retry_after.into_iter().chain(reset_delay).max().unwrap_or_default();
    if !delay.is_zero() {
        Some(delay)
    } else if matches!(status, fetch::StatusCode::TOO_MANY_REQUESTS | fetch::StatusCode::FORBIDDEN) {
        Some(DEFAULT_RATE_LIMIT_BACKOFF)
    } else {
        None
    }
}

/// Parses a Retry-After value relative to the response observation time.
fn parse_retry_after(value: &str, now_secs: i64) -> Option<Duration> {
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let retry_at = jiff::fmt::rfc2822::DateTimeParser::new().parse_timestamp(value).ok()?;
    Some(Duration::from_secs(
        retry_at.as_second().saturating_sub(now_secs).max(0).cast_unsigned(),
    ))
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use fetch::StatusCode;

    use super::{DEFAULT_RATE_LIMIT_BACKOFF, compute_rate_limit_backoff};

    #[test]
    fn normal_github_response_does_not_schedule_backoff() {
        let delay = compute_rate_limit_backoff(StatusCode::OK, Some(1), Some(2_000), Some(Duration::from_secs(100)), 1_000);

        assert_eq!(delay, None);
    }

    #[test]
    fn exhausted_quota_schedules_until_reset() {
        let delay = compute_rate_limit_backoff(StatusCode::OK, Some(0), Some(1_065), Some(Duration::from_secs(30)), 1_000);

        assert_eq!(delay, Some(Duration::from_secs(65)));
    }

    #[test]
    fn rate_limit_status_uses_longest_header_delay() {
        for (status, reset_at, retry_after) in [
            (StatusCode::TOO_MANY_REQUESTS, 1_030, Duration::from_secs(65)),
            (StatusCode::FORBIDDEN, 1_065, Duration::from_secs(30)),
        ] {
            let delay = compute_rate_limit_backoff(status, Some(10), Some(reset_at), Some(retry_after), 1_000);

            assert_eq!(delay, Some(Duration::from_secs(65)));
        }
    }

    #[test]
    fn forbidden_permission_denial_does_not_schedule_backoff() {
        let delay = compute_rate_limit_backoff(StatusCode::FORBIDDEN, Some(50), Some(2_800), None, 1_000);

        assert_eq!(delay, None);
    }

    #[test]
    fn headerless_rate_limit_status_uses_default_backoff() {
        let delay = compute_rate_limit_backoff(StatusCode::TOO_MANY_REQUESTS, None, None, None, 1_000);

        assert_eq!(delay, Some(DEFAULT_RATE_LIMIT_BACKOFF));
    }
}
