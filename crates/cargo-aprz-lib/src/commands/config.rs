// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::{fs, io};

use camino::{Utf8Path, Utf8PathBuf};
use ohno::{IntoAppError, app_err};
use semver::{Version, VersionReq};
use serde::{Deserialize, Serialize};

use crate::Result;
use crate::expr::Expression;
use crate::facts::BugLabelMatcher;

/// The default configuration TOML content, embedded from `default_config.toml`
pub const DEFAULT_CONFIG_TOML: &str = include_str!("../../default_config.toml");

/// An entry in the allow list that exempts a specific crate+version from triggering
/// error exit codes when using `--error-if-medium-risk` or `--error-if-high-risk`.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AllowListEntry {
    /// The crate name to allow
    pub name: String,

    /// A semver version requirement (e.g. `"^1.0"`, `">=2.0, <3.0"`, `"=1.2.3"`, `"*"`)
    pub version: VersionReq,
}

impl AllowListEntry {
    /// Check if this entry matches the given crate name and version.
    #[must_use]
    pub fn matches(&self, name: &str, version: &Version) -> bool {
        self.name == name && self.version.matches(version)
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Crates that are exempt from triggering error exit codes with `--error-if-medium-risk` or `--error-if-high-risk`
    #[serde(default)]
    pub allow_list: Vec<AllowListEntry>,

    /// Expressions that must ALL evaluate to true for the crate to avoid being flagged as high risk
    #[serde(default)]
    pub high_risk: Vec<Expression>,

    /// Expressions that must ALL evaluate to true for the crate to be accepted
    #[serde(default)]
    pub eval: Vec<Expression>,

    /// Issue label patterns that mark an issue as a bug. Patterns are case-insensitive regular
    /// expressions matched anywhere within the label, so `bug` also matches labels such as
    /// `C-bug` and `type: bug`. Anchor a pattern with `^` and `$` to require an exact match.
    /// An empty list disables bug classification, leaving all bug metrics at zero.
    #[serde(default = "default_bug_labels")]
    pub bug_labels: Vec<String>,

    /// Score threshold below which a crate is considered medium risk (0..100)
    #[serde(default = "default_medium_risk_threshold")]
    pub medium_risk_threshold: f64,
    /// Score threshold at or above which a crate is considered low risk (0..100)
    #[serde(default = "default_low_risk_threshold")]
    pub low_risk_threshold: f64,

    /// Optional Fact Service base URL.
    #[serde(default)]
    pub backend_url: Option<String>,
}

/// Default label patterns that identify an issue as a bug.
fn default_bug_labels() -> Vec<String> {
    vec![
        "bug".to_string(),
        "crash".to_string(),
        "defect".to_string(),
        "regression".to_string(),
    ]
}

const fn default_medium_risk_threshold() -> f64 {
    30.0
}
const fn default_low_risk_threshold() -> f64 {
    70.0
}

impl Config {
    /// Check if a crate is on the allow list.
    #[must_use]
    pub fn is_allowed(&self, name: &str, version: &Version) -> bool {
        self.allow_list.iter().any(|entry| entry.matches(name, version))
    }

    /// Compile the configured bug label patterns into a matcher.
    ///
    /// # Errors
    ///
    /// Returns an error if any pattern is not a valid regular expression.
    pub fn bug_label_matcher(&self) -> Result<BugLabelMatcher> {
        BugLabelMatcher::new(&self.bug_labels)
    }

    /// Load configuration from a file or use defaults
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or parsed
    pub fn load(workspace_root: &Utf8Path, config_path: Option<&Utf8PathBuf>) -> Result<Self> {
        let (final_path, text) = if let Some(path) = config_path {
            let text = fs::read_to_string(path).into_app_err_with(|| format!("reading cargo-aprz configuration file '{path}'"))?;
            (path.clone(), text)
        } else {
            // Look for aprz.toml
            let path = workspace_root.join("aprz.toml");
            match fs::read_to_string(&path) {
                Ok(text) => (path, text),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    // No config file found, use defaults
                    return Ok(Self::default());
                }
                Err(e) => return Err(e).into_app_err_with(|| format!("reading cargo-aprz configuration file '{path}'")),
            }
        };

        let config: Self = toml::from_str(&text).into_app_err_with(|| format!("parsing configuration file '{final_path}'"))?;
        config.validate()?;

        Ok(config)
    }

    /// Save the default configuration to a TOML file
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be written
    pub fn save_default(output_path: &Utf8Path) -> Result<()> {
        fs::write(output_path, DEFAULT_CONFIG_TOML).into_app_err_with(|| format!("writing default configuration to {output_path}"))?;
        Ok(())
    }

    /// Validate configuration values
    ///
    /// # Errors
    ///
    /// Returns an error if threshold values are out of range or inconsistent
    fn validate(&self) -> Result<()> {
        // Compiling the patterns here reports invalid regular expressions when the
        // configuration is loaded rather than when issues are first classified.
        let _ = self.bug_label_matcher()?;
        if let Some(value) = &self.backend_url {
            let url = url::Url::parse(value).into_app_err_with(|| format!("parsing backend_url '{value}'"))?;
            if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
                return Err(app_err!("backend_url must be an HTTP(S) URL with a host"));
            }
        }

        if !(0.0..=100.0).contains(&self.medium_risk_threshold) {
            return Err(app_err!(
                "medium_risk_threshold must be between 0 and 100, got {}",
                self.medium_risk_threshold
            ));
        }

        if !(0.0..=100.0).contains(&self.low_risk_threshold) {
            return Err(app_err!(
                "low_risk_threshold must be between 0 and 100, got {}",
                self.low_risk_threshold
            ));
        }

        if self.medium_risk_threshold >= self.low_risk_threshold {
            return Err(app_err!(
                "medium_risk_threshold ({}) must be less than low_risk_threshold ({})",
                self.medium_risk_threshold,
                self.low_risk_threshold
            ));
        }

        Ok(())
    }
}

impl Default for Config {
    fn default() -> Self {
        toml::from_str(DEFAULT_CONFIG_TOML).expect("default_config.toml should be valid TOML that deserializes to Config")
    }
}
