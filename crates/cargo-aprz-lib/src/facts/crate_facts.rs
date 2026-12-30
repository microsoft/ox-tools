// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::ProviderResult;
use super::advisories::AdvisoryData;
use super::codebase::{CodeData, GitData};
use super::coverage::CoverageData;
use super::crate_spec::CrateSpec;
use super::crates::CratesData;
use super::docs::DocsData;
use super::hosting::HostingData;

/// Comprehensive facts about a crate collected from various providers
#[derive(Debug)]
pub struct CrateFacts {
    pub crate_spec: CrateSpec,
    pub crates_data: ProviderResult<CratesData>,
    pub hosting_data: ProviderResult<HostingData>,
    pub advisory_data: ProviderResult<AdvisoryData>,
    pub code_data: ProviderResult<CodeData>,
    pub git_data: ProviderResult<GitData>,
    pub coverage_data: ProviderResult<CoverageData>,
    pub docs_data: ProviderResult<DocsData>,
}
