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
use crate::telemetry::{Operation, emit_operation, sink};
use crate::workers::providers::{ProviderClient, ProviderConfig, bounded_body, endpoint};

const PAGE_SIZE: u32 = 100;
const MAX_RECORDS: usize = 1_000;
const WINDOW_DAYS: i64 = 365 * 10;
const RESPONSE_LIMIT: u64 = 8 * 1024 * 1024;

use crate::rate_control::{UpstreamOutcome, UpstreamService};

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
    let durable_client = (!client.has_durable_rate_state())
        .then(|| store.cloned())
        .flatten()
        .map(ProviderClient::with_store)
        .map(|durable| durable.with_traffic_class(client.traffic_class()));
    let client = durable_client.as_ref().unwrap_or(client);
    let repo = RepoSpec::parse(&Url::parse(target_key).into_app_err("parsing repository target key")?)
        .into_app_err("validating repository target key")?;
    let (base, subscribers_field, service, is_github) = match repo.host() {
        "github.com" => (&config.github_base_url, "subscribers_count", UpstreamService::Github, true),
        "codeberg.org" => (&config.codeberg_base_url, "watchers_count", UpstreamService::Codeberg, false),
        host => return Err(app_err!("unsupported hosting provider {host}")),
    };
    let root = format!("repos/{}/{}", repo.owner(), repo.repo());
    let repository_url = endpoint(base, &root)?;
    let repository = match request_json::<Repository>(client, repository_url, service).await? {
        HostingRequestOutcome::Ready(response) => response.value,
        HostingRequestOutcome::RateLimited(delay) => return Ok(HostingOutcome::RateLimited(delay)),
    };

    let since = Timestamp::from_second(now_secs.saturating_sub(WINDOW_DAYS * 86_400))
        .into_app_err("constructing hosting updated_since timestamp")?
        .to_string();
    let raw = match collect_issues(client, base, &root, &since, service, is_github).await? {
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
    base: &Url,
    root: &str,
    since: &str,
    service: UpstreamService,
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
        let response = match request_json::<Vec<Issue>>(client, issues_url, service).await? {
            HostingRequestOutcome::Ready(response) => response,
            HostingRequestOutcome::RateLimited(delay) => return Ok(HostingRequestOutcome::RateLimited(delay)),
        };
        let records = response.value;
        let count = records.len();
        raw.extend(records.into_iter().take(MAX_RECORDS - raw.len()));
        emit_operation(
            &sink(),
            Operation {
                operation: "fetched hosting issues page",
                outcome: "completed",
                upstream_service: Some(if is_github { "github" } else { "codeberg" }),
                ..Operation::default()
            },
            false,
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
    url: Url,
    service: UpstreamService,
) -> Result<HostingRequestOutcome<HostingResponse<T>>, ohno::AppError>
where
    T: serde::de::DeserializeOwned,
{
    let request_url = url.clone();
    let request = client.get_hosting(service, url).await?;
    let response = match request {
        UpstreamOutcome::Ready(response) => response,
        UpstreamOutcome::Deferred(delay) => return Ok(HostingRequestOutcome::RateLimited(delay)),
    };
    let next = response
        .headers()
        .get("link")
        .and_then(|header| header.to_str().ok())
        .and_then(|header| parse_next_link(header, &request_url));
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
