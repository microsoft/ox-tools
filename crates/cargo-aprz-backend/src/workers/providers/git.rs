// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::time::Duration;
use std::ffi::OsStr;
use std::path::Path;

use cargo_aprz_protocol::{GitPayload, RepoSpec};
use ohno::IntoAppError;
use url::Url;

use crate::rate_control::{UpstreamOutcome, UpstreamService};
use crate::telemetry::{Operation, emit_operation, emit_upstream_rate_limited, emit_upstream_request, sink};
use crate::workers::providers::{ProviderClient, ProviderConfig, process};

// All Git commands share this deadline, leaving room under the 20-minute Queue lease.
const PROCESS_TIMEOUT: Duration = Duration::from_mins(10);
const DAY_SECS: i64 = 86_400;
const MAX_WORKFLOW_FILES: usize = 100;
const MAX_WORKFLOW_BYTES: usize = 512 * 1024;
// Large histories remain useful while the finite bound prevents a single Git process from exhausting memory.
const MAX_TEXT_OUTPUT_BYTES: usize = 64 * 1024 * 1024;

/// Collects repository history and workflow facts without checking out a worktree.
///
/// # Errors
///
/// Returns an error when Git setup, cloning, inspection, or timeout handling fails.
pub async fn collect(config: &ProviderConfig, target_key: &str, now_secs: i64) -> Result<GitPayload, ohno::AppError> {
    collect_controlled(&ProviderClient::new(), config, target_key, now_secs)
        .await?
        .into_result(UpstreamService::Git)
}

pub(crate) async fn collect_controlled(
    client: &ProviderClient,
    config: &ProviderConfig,
    target_key: &str,
    now_secs: i64,
) -> Result<UpstreamOutcome<GitPayload>, ohno::AppError> {
    let stopwatch = tick::Clock::new_tokio().stopwatch();
    let acquired = client.acquire(UpstreamService::Git).await?;
    let permit = match acquired {
        UpstreamOutcome::Ready(permit) => permit,
        UpstreamOutcome::Deferred(delay) => return Ok(UpstreamOutcome::Deferred(delay)),
    };
    let result = collect_uncontrolled(config, target_key, now_secs).await;
    drop(permit);
    match result {
        Ok(payload) => {
            emit_upstream_request(
                &sink(),
                "git_clone",
                UpstreamService::Git.as_str(),
                None,
                u64::try_from(stopwatch.elapsed().as_millis()).unwrap_or(u64::MAX),
                "completed",
                None,
            );
            Ok(UpstreamOutcome::Ready(payload))
        }
        Err(error) if is_rate_limit_error(&error) => {
            let delay = UpstreamService::Git.policy().cooldown;
            client.record_error_cooldown(UpstreamService::Git, delay).await?;
            emit_upstream_request(
                &sink(),
                "git_clone",
                UpstreamService::Git.as_str(),
                None,
                u64::try_from(stopwatch.elapsed().as_millis()).unwrap_or(u64::MAX),
                "rate_limited",
                None,
            );
            emit_upstream_rate_limited(&sink(), "git_clone", UpstreamService::Git.as_str(), None, delay.as_secs(), None);
            Ok(UpstreamOutcome::Deferred(delay))
        }
        Err(error) => {
            let message = error.to_string();
            let duration_ms = u64::try_from(stopwatch.elapsed().as_millis()).unwrap_or(u64::MAX);
            emit_upstream_request(
                &sink(),
                "git_clone",
                UpstreamService::Git.as_str(),
                None,
                duration_ms,
                "failed",
                None,
            );
            emit_operation(
                &sink(),
                Operation {
                    operation: "git_clone",
                    duration_ms: Some(duration_ms),
                    outcome: "failed",
                    error_kind: Some("git"),
                    error: Some(&message),
                    upstream_service: Some(UpstreamService::Git.as_str()),
                    ..Operation::default()
                },
                true,
            );
            Err(error)
        }
    }
}

async fn collect_uncontrolled(config: &ProviderConfig, target_key: &str, now_secs: i64) -> Result<GitPayload, ohno::AppError> {
    let repo = RepoSpec::parse(&Url::parse(target_key).into_app_err("parsing repository target key")?)
        .into_app_err("validating repository target key")?;
    let clone_url = config.repo_clone_url_resolver.resolve(&repo)?;
    let work = tempfile::Builder::new()
        .prefix("cargo-aprz-git-")
        .tempdir_in(std::env::temp_dir())
        .into_app_err("creating Git worker directory")?;
    let checkout = work.path().join("repo");
    let clone_url = clone_url.to_string();
    let deadline = tokio::time::Instant::now() + PROCESS_TIMEOUT;
    run_git(
        work.path(),
        &[
            OsStr::new("-c"),
            OsStr::new("core.hooksPath=/dev/null"),
            OsStr::new("-c"),
            OsStr::new("submodule.recurse=false"),
            OsStr::new("clone"),
            OsStr::new("--filter=blob:none"),
            OsStr::new("--no-checkout"),
            OsStr::new("--single-branch"),
            OsStr::new("--no-tags"),
            OsStr::new(&clone_url),
            checkout.as_os_str(),
        ],
        deadline,
    )
    .await?;

    let contributors = run_lines(
        &checkout,
        &[
            OsStr::new("-C"),
            checkout.as_os_str(),
            OsStr::new("shortlog"),
            OsStr::new("-sne"),
            OsStr::new("--all"),
        ],
        deadline,
    )
    .await?
    .lines()
    .count() as u64;
    let commits = run_lines(
        &checkout,
        &[
            OsStr::new("-C"),
            checkout.as_os_str(),
            OsStr::new("log"),
            OsStr::new("--format=%at"),
        ],
        deadline,
    )
    .await?;
    let (commit_count, first, last, windows) = summarize_commits(&commits, now_secs);
    let workflows = workflow_facts(&checkout, deadline).await?;

    Ok(GitPayload {
        contributors,
        commits_last_90_days: windows[0],
        commits_last_180_days: windows[1],
        commits_last_365_days: windows[2],
        commit_count,
        first_commit_at: first,
        last_commit_at: last,
        workflows_detected: workflows.0,
        miri_detected: workflows.1,
        clippy_detected: workflows.2,
    })
}

fn is_rate_limit_stderr(stderr: &str) -> bool {
    let stderr = stderr.to_ascii_lowercase();
    stderr.contains("rate limit")
        || stderr.contains("too many requests")
        || contains_http_status_context(&stderr, "429")
        || (stderr.contains("http 403") && (stderr.contains("retry") || stderr.contains("quota")))
        || contains_http_status_context(&stderr, "503")
}

fn contains_http_status_context(stderr: &str, status: &str) -> bool {
    [
        format!("http {status}"),
        format!("error: {status}"),
        format!("status {status}"),
        format!("returned error: {status}"),
    ]
    .iter()
    .any(|context| stderr.contains(context))
}

fn is_rate_limit_error(error: &ohno::AppError) -> bool {
    error.to_string().contains("git_rate_limited")
}

async fn workflow_facts(repo: &Path, deadline: tokio::time::Instant) -> Result<(bool, bool, bool), ohno::AppError> {
    let files = run_lines(
        repo,
        &[
            OsStr::new("-C"),
            repo.as_os_str(),
            OsStr::new("ls-tree"),
            OsStr::new("-r"),
            OsStr::new("--name-only"),
            OsStr::new("HEAD"),
            OsStr::new(".github/workflows"),
        ],
        deadline,
    )
    .await?;
    let files = files
        .lines()
        .filter(|path| {
            Path::new(path)
                .extension()
                .and_then(OsStr::to_str)
                .is_some_and(|extension| extension.eq_ignore_ascii_case("yml") || extension.eq_ignore_ascii_case("yaml"))
        })
        .take(MAX_WORKFLOW_FILES)
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();
    let mut detected = false;
    let mut miri = false;
    let mut clippy = false;
    for path in files {
        let object = format!("HEAD:{path}");
        let contents = run_output(
            repo,
            &[OsStr::new("-C"), repo.as_os_str(), OsStr::new("show"), OsStr::new(&object)],
            MAX_WORKFLOW_BYTES,
            deadline,
        )
        .await?;
        detected = true;
        let text = String::from_utf8_lossy(&contents);
        miri |= contains_ascii_case_insensitive(&text, "miri");
        clippy |= contains_ascii_case_insensitive(&text, "clippy");
    }
    Ok((detected, miri, clippy))
}

fn summarize_commits(output: &str, now_secs: i64) -> (u64, i64, i64, [u64; 3]) {
    let mut timestamps = output
        .lines()
        .filter_map(|line| line.trim().parse::<i64>().ok())
        .collect::<Vec<_>>();
    timestamps.sort_unstable();
    let thresholds = [90, 180, 365].map(|days| now_secs.saturating_sub(days * DAY_SECS));
    let windows = thresholds.map(|threshold| timestamps.iter().filter(|timestamp| **timestamp >= threshold).count() as u64);
    (
        timestamps.len() as u64,
        timestamps.first().copied().unwrap_or(0),
        timestamps.last().copied().unwrap_or(0),
        windows,
    )
}

async fn run_lines(directory: &Path, arguments: &[&OsStr], deadline: tokio::time::Instant) -> Result<String, ohno::AppError> {
    let output = run_output(directory, arguments, MAX_TEXT_OUTPUT_BYTES, deadline).await?;
    String::from_utf8(output).into_app_err("Git output is not UTF-8")
}

async fn run_git(directory: &Path, arguments: &[&OsStr], deadline: tokio::time::Instant) -> Result<(), ohno::AppError> {
    _ = run_output(directory, arguments, 8 * 1024 * 1024, deadline).await?;
    Ok(())
}

async fn run_output(
    directory: &Path,
    arguments: &[&OsStr],
    output_limit: usize,
    deadline: tokio::time::Instant,
) -> Result<Vec<u8>, ohno::AppError> {
    let command = offspring::Command::new("git")
        .current_dir(directory)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(arguments);
    process::run_classified(command, "Git command", output_limit, deadline, |stderr| {
        Some(if is_rate_limit_stderr(stderr) {
            "git_rate_limited"
        } else {
            "git_clone_failed"
        })
    })
    .await
}

fn contains_ascii_case_insensitive(text: &str, needle: &str) -> bool {
    let needle = needle.as_bytes();
    text.as_bytes()
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

#[cfg(test)]
mod rate_limit_tests {
    use super::is_rate_limit_stderr;

    #[test]
    fn recognizes_upstream_git_rate_limits() {
        for stderr in [
            "remote: too many requests",
            "The requested URL returned error: 429",
            "remote: http 429",
            "fatal: error: 429 while fetching",
            "fatal: status 429",
            "fatal: unable to access: HTTP 403 rate limit exceeded",
            "error: 503 temporarily unavailable; Retry-After: 60",
            "remote: http 503",
            "fatal: status 503",
            "The requested URL returned error: 503",
        ] {
            assert!(is_rate_limit_stderr(stderr), "{stderr}");
        }
    }

    #[test]
    fn preserves_permission_and_transport_errors() {
        for stderr in [
            "HTTP 403: repository access denied",
            "HTTP 404 not found",
            "fatal: repository path /tmp/project-429/cache was not found",
        ] {
            assert!(!is_rate_limit_stderr(stderr), "{stderr}");
        }
    }
}
