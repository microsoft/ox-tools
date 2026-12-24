// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use cargo_aprz_protocol::{CoveragePayload, RepoSpec};
use ohno::{IntoAppError, app_err};
use serde::Deserialize;
use url::Url;

use crate::workers::providers::{ProviderClient, ProviderConfig, bounded_body, endpoint};

const RESPONSE_LIMIT: u64 = 2 * 1024 * 1024;

/// Collects the branch coverage reported by Codecov for one repository.
///
/// # Errors
///
/// Returns an error when Codecov does not support the forge or returns invalid data.
pub async fn collect(client: &ProviderClient, config: &ProviderConfig, target_key: &str) -> Result<CoveragePayload, ohno::AppError> {
    let repo = RepoSpec::parse(&Url::parse(target_key).into_app_err("parsing repository target key")?)
        .into_app_err("validating repository target key")?;
    let service = match repo.host() {
        "github.com" => "github",
        "gitlab.com" => "gitlab",
        "bitbucket.org" => "bitbucket",
        host => return Err(app_err!("Codecov does not support {host} repositories")),
    };
    let url = endpoint(
        &config.codecov_base_url,
        &format!("api/v2/{service}/{}/repos/{}", repo.owner(), repo.repo()),
    )?;
    let response = client.get(url, "application/json").await?;
    let body = bounded_body(response, RESPONSE_LIMIT, "Codecov API request").await?;
    let result: CodecovResponse = serde_json::from_slice(&body).into_app_err("parsing Codecov response")?;
    let code_coverage_percentage = result
        .totals
        .and_then(|totals| totals.coverage)
        .or(result.coverage)
        .ok_or_else(|| app_err!("Codecov response does not contain a coverage percentage"))?;
    Ok(CoveragePayload { code_coverage_percentage })
}

#[derive(Deserialize)]
struct CodecovResponse {
    #[serde(default)]
    coverage: Option<f64>,
    #[serde(default)]
    totals: Option<CodecovTotals>,
}

#[derive(Deserialize)]
struct CodecovTotals {
    coverage: Option<f64>,
}
