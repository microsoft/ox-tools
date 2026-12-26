// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Common processing logic shared between crates and deps commands.

use core::fmt::Write as _;
use core::time::Duration;
use std::fs;
use std::io::{IsTerminal, Write, stderr, stdout};
use std::sync::Arc;

use camino::{Utf8Path, Utf8PathBuf};
use cargo_metadata::{Metadata, MetadataCommand};
use clap::{Args, ValueEnum};
use jiff::ZonedDateTime;
use ohno::IntoAppError;

use super::ProgressReporter;
use super::config::Config;
use crate::Result;
use crate::commands::Host;
use crate::expr::{ExpressionDisposition, ExpressionOutcome, Risk, evaluate};
use crate::facts::{Collector, CrateFacts, CrateRef, ProviderResult};
use crate::metrics::flatten;
use crate::reports::{ConsoleOutputMode, ReportableCrate, generate_console, generate_csv, generate_html, generate_json, generate_xlsx};

const RUST_LOG_ENV: &str = "RUST_LOG";

/// Color mode configuration for output
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ColorMode {
    /// Always use colors
    Always,

    /// Never use colors
    Never,

    /// Use colors if the output is a terminal, otherwise don't use colors
    Auto,
}

/// Log level for diagnostic output
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LogLevel {
    /// No logging output
    None,

    /// Only error messages
    Error,

    /// Warning and error messages
    Warn,

    /// Info, warning, and error messages
    Info,

    /// Debug, info, warning, and error messages
    Debug,

    /// Trace, debug, info, warning, and error messages
    Trace,
}

/// Individual sections that can be shown in console output
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ConsoleSection {
    /// Show the appraisal risk level
    Appraisal,

    /// Show the reasons to justify the appraisal
    Reasons,

    /// Show individual metrics
    Metrics,
}

/// Common arguments shared between crates and deps commands
#[derive(Args, Debug)]
pub struct CommonArgs {
    /// Path to Cargo.toml file
    #[arg(long, default_value = "Cargo.toml", value_name = "PATH")]
    pub manifest_path: Utf8PathBuf,

    /// Path to configuration file (default is `aprz.toml`)
    #[arg(long, short = 'c', value_name = "PATH")]
    pub config: Option<Utf8PathBuf>,

    /// Control when to use colored output
    #[arg(long, value_name = "WHEN", default_value = "auto")]
    pub color: ColorMode,

    /// Fact Service base URL.
    #[arg(long, value_name = "URL", env = "APRZ_BACKEND_URL")]
    pub backend_url: Option<url::Url>,

    /// Optional overall timeout for pending Fact Service resources (waits indefinitely when omitted).
    #[arg(long, value_name = "DURATION", value_parser = super::duration::parse)]
    pub wait_timeout: Option<Duration>,

    /// Set the logging level for diagnostic output
    #[arg(long, value_name = "LEVEL", default_value = "none", global = true)]
    pub log_level: LogLevel,

    /// Output crate information to an Excel spreadsheet file
    #[arg(long, value_name = "PATH", help_heading = "Report Output")]
    pub excel: Option<Utf8PathBuf>,

    /// Output crate information to an HTML file
    #[arg(long, value_name = "PATH", help_heading = "Report Output")]
    pub html: Option<Utf8PathBuf>,

    /// Output crate information to a CSV file instead of to the terminal
    #[arg(long, value_name = "PATH", help_heading = "Report Output")]
    pub csv: Option<Utf8PathBuf>,

    /// Output crate information to a JSON file
    #[arg(long, value_name = "PATH", help_heading = "Report Output")]
    pub json: Option<Utf8PathBuf>,

    /// Output crate information to the console, showing the specified sections.
    /// Defaults to showing all sections. If omitted entirely, console output is shown only when no other reports are generated.
    #[arg(long, value_name = "SECTIONS", value_delimiter = ',', default_missing_value = "appraisal,reasons,metrics", num_args = 0..=1, help_heading = "Report Output")]
    pub console: Option<Vec<ConsoleSection>>,

    /// Exit with status code 1 if any crate is appraised as high risk
    #[arg(long)]
    pub error_if_high_risk: bool,

    /// Exit with status code 1 if any crate is appraised as medium or high risk
    #[arg(long)]
    pub error_if_medium_risk: bool,
}

pub struct Common<'a, H: super::Host> {
    pub collector: Collector,
    pub config: Config,
    host: &'a mut H,
    color: ColorMode,
    error_if_high_risk: bool,
    error_if_medium_risk: bool,
    console: Option<ConsoleOutputMode>,
    html: Option<Utf8PathBuf>,
    excel: Option<Utf8PathBuf>,
    csv: Option<Utf8PathBuf>,
    json: Option<Utf8PathBuf>,
}

// #[gamma::skip(fn_value.bool_false, fn_value.bool_true, tag = "native", reason = "stderr terminal attachment is host state; initialization policy is tested through diagnostic_terminal")]
fn diagnostic_is_terminal() -> bool {
    // #[gamma::skip(bool_expr.negate, reason = "The actual stderr terminal query is host state; deterministic command-policy tests use the owned override.", tag = "native")]
    stderr().is_terminal()
}

trait Initialization {
    fn workspace(&mut self, args: &CommonArgs) -> Result<(Metadata, Config)>;
    fn diagnostic_terminal(&mut self) -> bool;
    fn progress(&mut self, delay: Duration, use_colors: bool) -> ProgressReporter;
    fn progress_created(&mut self, _progress: &ProgressReporter) {}
    fn collector(&mut self, args: &CommonArgs, config: &Config, progress: ProgressReporter) -> Result<Collector>;
}

struct SystemInitialization<F> {
    configure: Option<F>,
    diagnostic_terminal: fn() -> bool,
}

impl<F: FnOnce(&mut MetadataCommand)> Initialization for SystemInitialization<F> {
    fn workspace(&mut self, args: &CommonArgs) -> Result<(Metadata, Config)> {
        let mut command = MetadataCommand::new();
        let _ = command.manifest_path(&args.manifest_path);
        self.configure.take().expect("initialization loads the workspace exactly once")(&mut command);
        let metadata = command.exec().into_app_err("retrieving workspace metadata")?;
        let config = Config::load(&metadata.workspace_root, args.config.as_ref())?;
        Ok((metadata, config))
    }

    fn diagnostic_terminal(&mut self) -> bool {
        (self.diagnostic_terminal)()
    }

    fn progress(&mut self, delay: Duration, use_colors: bool) -> ProgressReporter {
        ProgressReporter::new(delay, use_colors)
    }

    fn collector(&mut self, args: &CommonArgs, config: &Config, progress: ProgressReporter) -> Result<Collector> {
        let bug_label_matcher = config.bug_label_matcher()?;
        let backend_url = match &args.backend_url {
            Some(url) => Some(url.clone()),
            None => config.backend_url.as_deref().map(backend_url).transpose()?,
        };
        let backend_url = backend_url.unwrap_or_else(default_backend_url);
        Ok(Collector::new(backend_url, args.wait_timeout, bug_label_matcher.into(), progress))
    }
}

impl<'a, H: super::Host> Common<'a, H> {
    /// Create a new Common processor with logger, collector, and config
    ///
    /// # Errors
    ///
    /// Returns an error if the collector or config cannot be initialized
    pub fn new(host: &'a mut H, args: &CommonArgs) -> Result<Self> {
        Self::new_with_metadata(host, args, |_| {}).map(|(common, _metadata)| common)
    }

    pub fn new_with_metadata(host: &'a mut H, args: &CommonArgs, configure: impl FnOnce(&mut MetadataCommand)) -> Result<(Self, Metadata)> {
        Self::init_logging(args.log_level);
        Self::new_with_initialization(
            host,
            args,
            &mut SystemInitialization {
                configure: Some(configure),
                diagnostic_terminal: diagnostic_is_terminal,
            },
        )
    }

    /// Initializes command state, creating progress before the collector.
    fn new_with_initialization(host: &'a mut H, args: &CommonArgs, initialization: &mut impl Initialization) -> Result<(Self, Metadata)> {
        let (metadata, config) = initialization.workspace(args)?;
        let delay = progress_delay(args.log_level);
        let use_colors_for_progress = output_uses_colors(args.color, initialization.diagnostic_terminal());
        let progress_reporter = initialization.progress(delay, use_colors_for_progress);
        initialization.progress_created(&progress_reporter);

        let collector = initialization.collector(args, &config, progress_reporter)?;

        let console = args.console.as_ref().map(|sections| ConsoleOutputMode {
            appraisal: sections.contains(&ConsoleSection::Appraisal),
            reasons: sections.contains(&ConsoleSection::Reasons),
            metrics: sections.contains(&ConsoleSection::Metrics),
        });

        Ok((
            Self {
                collector,
                config,
                host,
                color: args.color,
                error_if_high_risk: args.error_if_high_risk,
                error_if_medium_risk: args.error_if_medium_risk,
                console,
                html: args.html.clone(),
                excel: args.excel.clone(),
                csv: args.csv.clone(),
                json: args.json.clone(),
            },
            metadata,
        ))
    }

    /// Initialize logger based on log level
    fn init_logging(log_level: LogLevel) {
        let Some(level) = log_filter(log_level) else {
            return;
        };

        let env = env_logger::Env::default().filter_or(RUST_LOG_ENV, level);

        Self::configure_logging(&mut env_logger::Builder::from_env(env), log_level).init();
    }

    fn configure_logging(builder: &mut env_logger::Builder, log_level: LogLevel) -> &mut env_logger::Builder {
        builder
            .format_timestamp(None)
            .format_module_path(false)
            .format_target(matches!(log_level, LogLevel::Debug | LogLevel::Trace))
    }

    // The collector only fails as a whole if a provider gives up before it can report per-crate
    // results, which no mocked world can produce: every provider failure is recorded against the
    // crate it belongs to instead. The error arm stays for the day that changes.
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub async fn process_crates(&self, crates: &[CrateRef], suggestions: bool) -> Result<Vec<CrateFacts>> {
        self.collector
            .collect(crates, suggestions)
            .await
            .inspect_err(|error| eprintln!("{error:#}"))
            .map(Iterator::collect)
    }

    pub fn report(&mut self, processed_crates: impl IntoIterator<Item = CrateFacts>) -> Result<()> {
        Reporting {
            config: &self.config,
            host: self.host,
            color: self.color,
            error_if_high_risk: self.error_if_high_risk,
            error_if_medium_risk: self.error_if_medium_risk,
            console: &self.console,
            html: &self.html,
            excel: &self.excel,
            csv: &self.csv,
            json: &self.json,
        }
        .report(processed_crates)
    }
}

/// Borrows only report inputs, independently of collector and command initialization.
struct Reporting<'a, H: Host> {
    config: &'a Config,
    host: &'a mut H,
    color: ColorMode,
    error_if_high_risk: bool,
    error_if_medium_risk: bool,
    console: &'a Option<ConsoleOutputMode>,
    html: &'a Option<Utf8PathBuf>,
    excel: &'a Option<Utf8PathBuf>,
    csv: &'a Option<Utf8PathBuf>,
    json: &'a Option<Utf8PathBuf>,
}

impl<H: Host> Reporting<'_, H> {
    fn report(&mut self, processed_crates: impl IntoIterator<Item = CrateFacts>) -> Result<()> {
        self.report_with_writers(processed_crates, &ZonedDateTime::now(), write_text_report, write_excel_report)
    }

    fn report_with_writers(
        &mut self,
        processed_crates: impl IntoIterator<Item = CrateFacts>,
        now: &ZonedDateTime,
        mut write_text: impl FnMut(&Utf8Path, String) -> Result<()>,
        mut write_excel: impl FnMut(&[ReportableCrate], &Utf8Path) -> Result<()>,
    ) -> Result<()> {
        // Filter out crates with missing core data (can't be reported)
        let (analyzable_crates, failed_crates): (Vec<_>, Vec<_>) =
            processed_crates.into_iter().partition(|facts| facts.crates_data.is_found());

        // Log crates that couldn't be analyzed
        if !failed_crates.is_empty() {
            let mut error_output = self.host.error();
            report_unanalyzable_crates(&mut error_output, &failed_crates);
        }
        if analyzable_crates.is_empty() && !failed_crates.is_empty() {
            return Err(ohno::app_err!("the Fact Service could not appraise any requested crate or version"));
        }

        // Flatten crate facts into metrics and optionally evaluate, creating ReportableCrate instances
        let has_expressions = has_expressions(self.config);
        let should_eval = has_expressions || risk_error_requested(self.error_if_high_risk, self.error_if_medium_risk);

        let mut reportable_crates: Vec<ReportableCrate> = if should_eval {
            analyzable_crates
                .into_iter()
                .map(|facts| {
                    let metrics: Vec<_> = flatten(&facts).collect();
                    let evaluation = evaluate(
                        &self.config.high_risk,
                        &self.config.eval,
                        &metrics,
                        now,
                        self.config.medium_risk_threshold,
                        self.config.low_risk_threshold,
                    )?;

                    Ok(ReportableCrate::new(
                        Arc::clone(facts.crate_spec.name_arc()),
                        Arc::clone(facts.crate_spec.version_arc()),
                        metrics,
                        Some(evaluation),
                    ))
                })
                .collect::<Result<Vec<_>>>()?
        } else {
            analyzable_crates
                .into_iter()
                .map(|facts| {
                    let metrics: Vec<_> = flatten(&facts).collect();
                    ReportableCrate::new(
                        Arc::clone(facts.crate_spec.name_arc()),
                        Arc::clone(facts.crate_spec.version_arc()),
                        metrics,
                        None,
                    )
                })
                .collect()
        };

        // Sort crates by name and version for consistent ordering
        sort_reportable_crates(&mut reportable_crates);

        let generating_reports = reports_requested(self.html.as_ref(), self.excel.as_ref(), self.csv.as_ref(), self.json.as_ref());

        // Show console output if:
        // - --console flag is explicitly set, OR
        // - No reports are being generated AND no --error-if flag is set
        let error_if = self.error_if_high_risk || self.error_if_medium_risk;
        let default_mode = ConsoleOutputMode::full();
        let console_mode = match &self.console {
            Some(mode) => Some(mode),
            None if default_console_enabled(generating_reports, error_if) => Some(&default_mode),
            None => None,
        };

        if let Some(mode) = console_mode
            && !reportable_crates.is_empty()
        {
            let mut console_output = String::new();
            // #[gamma::skip(bool_expr.negate, tag = "trivial", reason = "the real stdout terminal state is a process boundary; the complete color truth table is tested through output_uses_colors")]
            let use_colors = output_uses_colors(self.color, stdout().is_terminal());
            _ = generate_console(&reportable_crates, use_colors, mode, &mut console_output);
            let _ = write!(self.host.output(), "{console_output}");
        }

        if let Some(filename) = &self.html {
            let mut html = String::new();
            generate_html(&reportable_crates, &ZonedDateTime::now(), &mut html)
                .expect("writing HTML into a String cannot fail because fmt::Write for String is infallible");
            write_text(filename, html)?;
        }

        if let Some(filename) = &self.excel {
            write_excel(&reportable_crates, filename)?;
        }

        if let Some(filename) = &self.csv {
            let mut csv_output = String::new();
            generate_csv(&reportable_crates, &mut csv_output)
                .expect("writing CSV into a String cannot fail because fmt::Write for String is infallible");
            write_text(filename, csv_output)?;
        }

        if let Some(filename) = &self.json {
            let mut json_output = String::new();
            generate_json(&reportable_crates, &mut json_output)
                .expect("writing JSON into a String cannot fail because fmt::Write for String is infallible");
            write_text(filename, json_output)?;
        }

        // If --error-if-medium-risk flag is set, return error if any non-allowed crate is medium or high risk
        // If --error-if-high-risk flag is set, return error if any non-allowed crate is high risk
        check_risk_errors(
            &reportable_crates,
            self.config,
            self.error_if_medium_risk,
            self.error_if_high_risk,
            should_include_rejection_details(console_mode),
        )?;

        Ok(())
    }
}

const fn progress_delay(log_level: LogLevel) -> Duration {
    match log_level {
        LogLevel::None => Duration::from_millis(300),
        LogLevel::Error | LogLevel::Warn | LogLevel::Info | LogLevel::Debug | LogLevel::Trace => Duration::from_hours(365 * 24),
    }
}

const fn output_uses_colors(color: ColorMode, stream_is_terminal: bool) -> bool {
    match color {
        ColorMode::Always => true,
        ColorMode::Never => false,
        ColorMode::Auto => stream_is_terminal,
    }
}

fn default_backend_url() -> url::Url {
    url::Url::parse("https://aprz-pre01-d9byhch2d9gmddhv.b02.azurefd.net").expect("the documented default Fact Service URL is valid")
}

fn backend_url(value: &str) -> Result<url::Url> {
    let url = url::Url::parse(value).into_app_err_with(|| format!("parsing backend_url '{value}'"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(ohno::app_err!("backend_url must be an HTTP(S) URL with a host"));
    }
    Ok(url)
}

const fn risk_error_requested(error_if_high_risk: bool, error_if_medium_risk: bool) -> bool {
    error_if_high_risk || error_if_medium_risk
}

const fn default_console_enabled(generating_reports: bool, error_if: bool) -> bool {
    !generating_reports && !error_if
}

fn write_excel_report(reportable_crates: &[ReportableCrate], filename: &Utf8Path) -> Result<()> {
    let mut file = fs::File::create(filename)?;
    generate_xlsx(reportable_crates, &mut file)
}

fn write_text_report(filename: &Utf8Path, contents: String) -> Result<()> {
    fs::write(filename, contents)?;
    Ok(())
}

fn sort_reportable_crates(crates: &mut [ReportableCrate]) {
    crates.sort_by(|a, b| a.name.as_ref().cmp(b.name.as_ref()).then_with(|| a.version.cmp(&b.version)));
}

const fn has_expressions(config: &Config) -> bool {
    !config.high_risk.is_empty() || !config.eval.is_empty()
}

const fn reports_requested(
    html: Option<&Utf8PathBuf>,
    excel: Option<&Utf8PathBuf>,
    csv: Option<&Utf8PathBuf>,
    json: Option<&Utf8PathBuf>,
) -> bool {
    html.is_some() || excel.is_some() || csv.is_some() || json.is_some()
}

/// The `env_logger` filter for a log level, or `None` when logging is disabled.
const fn log_filter(log_level: LogLevel) -> Option<&'static str> {
    match log_level {
        LogLevel::None => None,
        LogLevel::Error => Some("error"),
        LogLevel::Warn => Some("warn"),
        LogLevel::Info => Some("info"),
        LogLevel::Debug => Some("debug"),
        LogLevel::Trace => Some("trace"),
    }
}

/// Explain, on the error stream, why each crate could not be appraised.
fn report_unanalyzable_crates<W: Write>(writer: &mut W, failed_crates: &[CrateFacts]) {
    let _ = writeln!(writer, "\nUnable to analyze {} crate(s)", failed_crates.len());
    for facts in failed_crates {
        match &facts.crates_data {
            ProviderResult::CrateNotFound => {
                let name = facts.crate_spec.name();
                let _ = writeln!(writer, "  Could not find information on crate '{name}'");
            }
            ProviderResult::VersionNotFound => {
                let _ = writeln!(
                    writer,
                    "  Could not find information on version {} of crate `{}`",
                    facts.crate_spec.version(),
                    facts.crate_spec.name()
                );
            }
            ProviderResult::Error(err) => {
                let _ = writeln!(writer, "  Could not gather information for crate '{}': {err:#}", facts.crate_spec);
            }
            ProviderResult::Found(_) | ProviderResult::Unavailable => {}
        }
    }
    if failed_crates
        .iter()
        .any(|facts| matches!(facts.crates_data, ProviderResult::CrateNotFound | ProviderResult::VersionNotFound))
    {
        let _ = writeln!(
            writer,
            "  Note: newly published crates and versions can take up to 1 day to appear in the daily crates.io catalog dump."
        );
    }
}

fn check_risk_errors(
    reportable_crates: &[ReportableCrate],
    config: &Config,
    error_if_medium_risk: bool,
    error_if_high_risk: bool,
    include_check_details: bool,
) -> Result<()> {
    // Keep the final error within a practical CI-log footprint while showing
    // enough independent failures to reveal whether rejection is widespread.
    const MAX_REJECTED_CRATES: usize = 20;
    // Per-crate detail is capped separately so one dependency cannot crowd out
    // diagnostics for the other blocking crates.
    const MAX_OUTCOMES_PER_CRATE: usize = 10;

    let rejected_risks: fn(Risk) -> bool = if error_if_medium_risk {
        |risk| matches!(risk, Risk::Medium | Risk::High)
    } else if error_if_high_risk {
        |risk| risk == Risk::High
    } else {
        return Ok(());
    };

    let rejected: Vec<_> = reportable_crates
        .iter()
        .filter(|crate_info| {
            crate_info
                .appraisal
                .as_ref()
                .is_some_and(|appraisal| rejected_risks(appraisal.risk()))
                && !config.is_allowed(&crate_info.name, &crate_info.version)
        })
        .collect();

    if rejected.is_empty() {
        return Ok(());
    }

    let threshold = if error_if_medium_risk { "medium or high risk" } else { "high risk" };
    let mut message = format!(
        "{} {} {} appraised as {threshold} and caused rejection:",
        rejected.len(),
        if rejected.len() == 1 { "crate" } else { "crates" },
        if rejected.len() == 1 { "was" } else { "were" }
    );

    let mut details_were_capped = rejected.len() > MAX_REJECTED_CRATES;
    for crate_info in rejected.iter().take(MAX_REJECTED_CRATES) {
        let appraisal = crate_info.appraisal.as_ref().expect("rejected crates have an appraisal");
        let _ = write!(message, "\n- {} v{}", crate_info.name, crate_info.version);

        if appraisal.is_required_check_failure() {
            let _ = write!(message, ": {} (weighted score not calculated)", appraisal.risk());
            details_were_capped |= append_non_passing_outcomes(
                &mut message,
                &appraisal.expression_outcomes,
                MAX_OUTCOMES_PER_CRATE,
                include_check_details,
                "required check",
                "required checks",
            );
        } else {
            let score = appraisal
                .weighted_score()
                .expect("appraisals other than required-check failures have weighted scores");
            let _ = write!(message, ": {} (score {score:.0})", appraisal.risk());
            if include_check_details {
                details_were_capped |= append_non_passing_outcomes(
                    &mut message,
                    &appraisal.expression_outcomes,
                    MAX_OUTCOMES_PER_CRATE,
                    true,
                    "non-passing outcome",
                    "non-passing outcomes",
                );
            }
        }
    }
    if rejected.len() > MAX_REJECTED_CRATES {
        let omitted = rejected.len() - MAX_REJECTED_CRATES;
        let _ = write!(
            message,
            "\n- ... and {omitted} more rejected {}",
            if omitted == 1 { "crate" } else { "crates" }
        );
    }
    // The pointer is unnecessary only when the console already rendered both
    // the appraisal and its reasons immediately before this concise error.
    if include_check_details && details_were_capped {
        message.push_str("\nRun with --console appraisal,reasons or write --json <path> for complete appraisal details.");
    }

    message.push_str(
        "\nReview the non-passing checks and remediate, upgrade, or replace the affected dependencies. \
         To acknowledge a temporary exception, add the exact crate name and version to [[allow_list]] in aprz.toml.",
    );

    Err(ohno::AppError::new(message))
}

fn append_non_passing_outcomes(
    message: &mut String,
    outcomes: &[ExpressionOutcome],
    limit: usize,
    include_details: bool,
    singular_tail_noun: &str,
    plural_tail_noun: &str,
) -> bool {
    // Pairing each outcome with the reason it could not be evaluated (`None` when it simply
    // failed) drops the passing outcomes, which have nothing to report.
    let relevant_outcomes: Vec<(&ExpressionOutcome, Option<&str>)> = outcomes
        .iter()
        .filter_map(|outcome| match &outcome.disposition {
            ExpressionDisposition::True => None,
            ExpressionDisposition::False => Some((outcome, None)),
            ExpressionDisposition::Failed(reason) => Some((outcome, Some(reason.as_str()))),
        })
        .collect();

    for (outcome, failure_reason) in relevant_outcomes.iter().take(limit) {
        if let Some(reason) = failure_reason {
            let _ = write!(message, "\n    - INCONCLUSIVE: {}", outcome.name);
            if include_details {
                let _ = write!(
                    message,
                    "; could not evaluate requirement: {} (error: {reason})",
                    outcome.description
                );
            }
        } else {
            let _ = write!(message, "\n    - FAILED: {}", outcome.name);
            if include_details {
                let _ = write!(message, "; expected: {}", outcome.description);
            }
        }
    }

    let omitted = relevant_outcomes.len().saturating_sub(limit);
    if omitted > 0 {
        let tail_noun = if omitted == 1 { singular_tail_noun } else { plural_tail_noun };
        let _ = write!(message, "\n    - ... and {omitted} more {tail_noun}");
        true
    } else {
        false
    }
}

fn should_include_rejection_details(console_mode: Option<&ConsoleOutputMode>) -> bool {
    console_mode.is_none_or(|mode| !(mode.appraisal && mode.reasons))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ohno::app_err;
    use semver::Version;

    use super::report_unanalyzable_crates;
    use crate::facts::{CrateFacts, CrateSpec, ProviderResult};

    const PUBLICATION_DELAY_NOTE: &str =
        "  Note: newly published crates and versions can take up to 1 day to appear in the daily crates.io catalog dump.";

    fn failed_facts(name: &str, result: ProviderResult<crate::facts::CratesData>) -> CrateFacts {
        CrateFacts {
            crate_spec: CrateSpec::from_arcs(Arc::from(name), Arc::new(Version::new(1, 0, 0))),
            crates_data: result,
            hosting_data: ProviderResult::Unavailable,
            advisory_data: ProviderResult::Unavailable,
            code_data: ProviderResult::Unavailable,
            git_data: ProviderResult::Unavailable,
            coverage_data: ProviderResult::Unavailable,
            docs_data: ProviderResult::Unavailable,
        }
    }

    #[test]
    fn publication_delay_note_appears_once_for_missing_crates_and_versions() {
        let failed_crates = [
            failed_facts("missing-crate", ProviderResult::CrateNotFound),
            failed_facts("missing-version", ProviderResult::VersionNotFound),
        ];
        let mut output = Vec::new();

        report_unanalyzable_crates(&mut output, &failed_crates);

        let output = String::from_utf8(output).expect("report output is valid UTF-8");
        assert_eq!(output.matches(PUBLICATION_DELAY_NOTE).count(), 1);
    }

    #[test]
    fn publication_delay_note_omitted_for_other_errors() {
        let failed_crates = [failed_facts(
            "provider-error",
            ProviderResult::Error(Arc::new(app_err!("provider failed"))),
        )];
        let mut output = Vec::new();

        report_unanalyzable_crates(&mut output, &failed_crates);

        let output = String::from_utf8(output).expect("report output is valid UTF-8");
        assert!(!output.contains(PUBLICATION_DELAY_NOTE));
    }
}
