// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::HashMap;
use std::io;

use camino::{Utf8Path, Utf8PathBuf};
use rustc_hash::FxHashMap;
use serde::Serialize;

use crate::host::Host;
use crate::report::spool::{Spool, write_pretty};
use crate::report::{FileFindings, Finding, FindingReason, Reporter, Summary, uri};

/// The schema every SARIF 2.1.0 log names, and which GitHub checks before it will ingest one.
const SCHEMA: &str = "https://json.schemastore.org/sarif-2.1.0.json";

/// The rule a plain misspelling is reported under.
const MISSPELLING: &str = "spellotron/misspelling";

/// The rule a word written with the wrong capitalization is reported under.
const CAPITALIZATION: &str = "spellotron/capitalization";

/// The rule a configured replacement is reported under.
const REPLACE: &str = "spellotron/replace";

/// The rule a known misspelling, corrected from the corpus, is reported under.
const CORRECTION: &str = "spellotron/correction";

/// The rule a term the project forbids outright is reported under.
const FORBIDDEN: &str = "spellotron/forbidden";

/// The rule a link whose target file is missing is reported under.
const LINK: &str = "spellotron/link";

/// The rule a link into a document with no such anchor is reported under.
const ANCHOR: &str = "spellotron/anchor";

/// The rule the minority of two spellings the project uses is reported under.
const VARIANT: &str = "spellotron/variant";

/// The one severity this tool reports at.
///
/// A misspelling is worth showing and never worth failing a merge over on its own, which is what
/// `warning` means to a code scanning service. The severity a project actually wants is a property
/// of the project, and is set on the GitHub side rather than guessed at here.
const WARNING: &str = "warning";

/// The presentation a code scanning service reads: one SARIF 2.1.0 log describing the whole run.
///
/// SARIF is what turns a check that fails a build into findings that appear on the diff, persist
/// across pushes, and can be triaged and dismissed. Results are encoded into a bounded-memory
/// spool as files arrive, then copied into the one final JSON value in source order.
#[derive(Debug)]
pub struct SarifReporter {
    /// The directory the artifact URIs are relative to.
    root: Utf8PathBuf,

    results: Spool,
    notifications: Spool,
}

impl SarifReporter {
    /// A reporter that reports paths relative to `root` and has gathered nothing yet.
    #[must_use]
    pub const fn new(root: Utf8PathBuf) -> Self {
        Self {
            root,
            results: Spool::new(),
            notifications: Spool::new(),
        }
    }

    #[cfg(test)]
    const fn for_spool_failure(root: Utf8PathBuf, sync_before_read: bool) -> Self {
        Self {
            root,
            results: Spool::for_failure_test(1, sync_before_read),
            notifications: Spool::for_failure_test(1, sync_before_read),
        }
    }
}

impl Reporter for SarifReporter {
    fn file(&mut self, _host: &mut dyn Host, file: &FileFindings<'_>) -> io::Result<()> {
        if
        // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "An empty findings slice only performs pure artifact/line-index bookkeeping and then an empty loop when the early return is removed.")]
        file.findings.is_empty() {
            return Ok(());
        }

        let artifact = ArtifactLocation {
            uri: uri::for_path(&self.root, file.path),
        };

        let index = &file.line_index;
        let line_starts = line_char_starts(file.source);

        // A fingerprint has to survive the same finding moving down the file, so it is derived
        // from what the finding is rather than from where it is. Two identical words on two
        // identical lines of one file are then indistinguishable, which the ordinal settles.
        let mut seen: FxHashMap<u64, usize> = FxHashMap::default();

        for finding in file.findings {
            let span = finding.span();
            let location = index.locate(span.start);
            let word = finding.word();
            let line_text = index.line_text(location.line).unwrap_or_default();

            let region = Region {
                start_line: location.line,
                start_column: location.column,
                end_column: location.column + word.chars().count(),

                // Character offsets rather than byte offsets. Both name a region of the same text
                // and SARIF allows either beside a line and column, but `byteOffset` describes a
                // *binary* region, which the specification requires be read independently of the
                // text properties beside it; a consumer would then be looking at two regions that
                // happen to be adjacent in one object. The spans this tool carries are in bytes,
                // so they are converted rather than relabeled.
                char_offset: line_starts.get(location.line - 1).copied().unwrap_or(
                    // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "LineIndex and line_char_starts are both constructed from the same source LF boundaries; locate clamps its byte offset to source length. The resulting zero-based line index always exists in line_char_starts, including empty source and a trailing LF.")]
                    0,
                ) + location.column
                    - 1,
                char_length: word.chars().count(),
            };

            let suggestions: Vec<&str> = finding.suggestions().collect();

            let (rule_id, rule_index, text) = classify(finding, &suggestions);

            let digest = fingerprint(&artifact.uri, word, line_text);
            let ordinal = seen
                .entry(
                    // #[gamma::skip(expr.decrement, expr.increment, tag = "resource-boundary", reason = "The shifted map key preserves digest grouping and does not change the rendered digest; only a particular 64-bit hash boundary can overflow.")]
                    digest,
                )
                .or_default();
            let fingerprint = format!("{digest:016x}{ordinal:x}");
            *ordinal += 1;

            // Exactly one suggestion, or none, which is the same rule `spellotron fix` applies
            // without `--interactive`. A word with three plausible corrections is a question for a
            // person, and offering an arbitrary one of them as *the* fix — one click away from
            // being committed — is worse than offering nothing.
            let fixes = match suggestions.as_slice() {
                [only] => vec![Fix {
                    description: Message {
                        text: format!("Replace `{word}` with `{only}`."),
                    },
                    artifact_changes: vec![ArtifactChange {
                        artifact_location: artifact.clone(),
                        replacements: vec![Replacement {
                            deleted_region: region.clone(),
                            inserted_content: Content { text: (*only).to_owned() },
                        }],
                    }],
                }],
                _ => Vec::new(),
            };

            self.results.push(&SarifResult {
                rule_id,
                rule_index,
                level: WARNING,
                message: Message { text },
                locations: vec![Location {
                    physical_location: PhysicalLocation {
                        artifact_location: artifact.clone(),
                        region,
                    },
                }],
                partial_fingerprints: HashMap::from([(FINGERPRINT_KEY, fingerprint)]),
                fixes,
            })?;
        }

        Ok(())
    }

    fn failure(&mut self, _host: &mut dyn Host, path: &Utf8Path, message: &str) -> io::Result<()> {
        // A file that could not be read is a fault in the run rather than a finding in the file,
        // so it goes where SARIF puts those and not into `results`, where it would be counted as
        // a misspelling and alerted on as one.
        self.notifications.push(&Notification {
            level: "error",
            message: Message { text: message.to_owned() },
            locations: vec![Location {
                physical_location: PhysicalLocation {
                    artifact_location: ArtifactLocation {
                        uri: uri::for_path(&self.root, path),
                    },
                    region: Region::default(),
                },
            }],
        })
    }

    fn finish(&mut self, host: &mut dyn Host, summary: Summary) -> io::Result<()> {
        let tool = Tool {
            driver: Driver {
                name: "spellotron",
                information_uri: env!("CARGO_PKG_REPOSITORY"),
                version: env!("CARGO_PKG_VERSION"),
                rules: rules(),
            },
        };
        let properties = RunProperties {
            files_checked: summary.files_checked,
            files_with_findings: summary.files_with_findings,
            findings: summary.findings,
            files_failed: summary.files_failed,
        };
        let out = host.out();

        writeln!(out, "{{")?;
        writeln!(out, "  \"$schema\": \"{SCHEMA}\",")?;
        writeln!(out, "  \"version\": \"2.1.0\",")?;
        writeln!(out, "  \"runs\": [")?;
        writeln!(out, "    {{")?;
        write!(out, "      \"tool\": ")?;
        write_pretty(out, &tool, 6)?;
        writeln!(out, ",")?;
        writeln!(out, "      \"invocations\": [")?;
        writeln!(out, "        {{")?;
        writeln!(out, "          \"executionSuccessful\": {},", summary.is_complete())?;
        write!(out, "          \"toolExecutionNotifications\": ")?;
        self.notifications.write_array(out, 12)?;
        writeln!(out)?;
        writeln!(out, "        }}")?;
        writeln!(out, "      ],")?;
        write!(out, "      \"results\": ")?;
        self.results.write_array(out, 8)?;
        writeln!(out, ",")?;
        write!(out, "      \"properties\": ")?;
        write_pretty(out, &properties, 6)?;
        writeln!(out)?;
        writeln!(out, "    }}")?;
        writeln!(out, "  ]")?;
        writeln!(out, "}}")
    }
}

/// The key the fingerprint is published under.
///
/// SARIF asks for a name and a version so that a producer can change how it computes a fingerprint
/// without a consumer mistaking the new value for a new finding.
const FINGERPRINT_KEY: &str = "spellotronWordAndLine/v1";

/// A value that identifies a finding across pushes.
///
/// Deliberately not a function of the line number: the whole point is that inserting a paragraph
/// above a misspelling must not re-alert on it. The line's text is included so that the same word
/// misspelled twice in one file stays two findings rather than collapsing into one.
fn fingerprint(uri: &str, word: &str, line: &str) -> u64 {
    // FNV-1a, written out rather than pulled in. A fingerprint has to mean the same thing on every
    // machine and in every release, which rules out `DefaultHasher` and makes a dependency whose
    // output could be retuned a liability rather than a convenience.
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    let mut hash = OFFSET;

    for byte in uri.bytes().chain([0]).chain(word.bytes()).chain([0]).chain(line.trim().bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }

    hash
}

/// The number of characters before the start of each line, indexed from zero.
///
/// SARIF counts characters where this tool counts bytes, and converting one finding at a time by
/// counting from the start of the file is quadratic in a file with many findings — which is
/// exactly the file someone runs the tool on.
fn line_char_starts(source: &str) -> Vec<usize> {
    let mut starts = vec![0];
    let mut count = 0;

    for line in source.split_inclusive('\n') {
        count += line.chars().count();
        starts.push(count);
    }

    starts
}

/// The rule a reason is reported under, and its position in the [`rules`] array.
///
/// The identifier and the index are returned together so that a result's `ruleIndex` cannot drift
/// from its `ruleId`: a mismatch there does not fail to parse, it silently labels every alert with
/// the wrong rule's description. The order here is the order [`rules`] declares them in.
const fn rule_for(reason: FindingReason) -> (&'static str, usize) {
    match reason {
        FindingReason::Unknown => (MISSPELLING, 0),
        FindingReason::Capitalization => (CAPITALIZATION, 1),
        FindingReason::Replacement => (REPLACE, 2),
        FindingReason::Correction => (CORRECTION, 3),
        FindingReason::Forbidden => (FORBIDDEN, 4),
        FindingReason::Link => (LINK, 5),
        FindingReason::Anchor => (ANCHOR, 6),
        FindingReason::Variant => (VARIANT, 7),
    }
}

/// The rule, its index, and the message a finding is reported with.
///
/// The four reasons are four different claims about a word, and a code scanning service groups,
/// filters, and dismisses by rule: reporting a configured replacement under the misspelling rule would let
/// dismissing one dismiss the other, and calling it a misspelling in the message would tell the
/// reader they mistyped a word the project simply forbids.
fn classify(finding: &Finding, suggestions: &[&str]) -> (&'static str, usize, String) {
    let word = finding.word();
    let reason = finding.reason();
    let (rule_id, rule_index) = rule_for(reason);

    let text = match reason {
        FindingReason::Unknown => format!("`{word}` is not in the dictionary{}", advice(suggestions)),
        FindingReason::Capitalization => format!("`{word}` is written `{}`", finding.expected().unwrap_or_default()),
        FindingReason::Replacement => format!("use `{}` instead of `{word}`", finding.expected().unwrap_or_default()),
        FindingReason::Correction => finding.expected().map_or_else(
            || format!("`{word}` is a known misspelling; did you mean one of: {}", suggestions.join(", ")),
            |correction| format!("`{word}` is a known misspelling of `{correction}`"),
        ),
        FindingReason::Forbidden => format!("`{word}` is forbidden by this project"),
        FindingReason::Variant => format!(
            "`{word}` is the spelling this project uses less: {}",
            finding.note().unwrap_or_default()
        ),
        FindingReason::Link => format!("`{word}` is a link to a file that does not exist{}", advice(suggestions)),
        FindingReason::Anchor => format!("`{word}` is a link to an anchor that file does not have{}", advice(suggestions)),
    };

    (rule_id, rule_index, text)
}

/// The near-misses, appended to a message that has already said what is wrong.
///
/// Empty when there are none, rather than a trailing invitation with nothing behind it.
fn advice(suggestions: &[&str]) -> String {
    if suggestions.is_empty() {
        String::new()
    } else {
        format!(", did you mean: {}", suggestions.join(", "))
    }
}

/// The kinds of finding this tool reports, described for a reader who has only the log.
///
/// Their order is the order [`rule_for`] indexes them in, and a mismatch there would mislabel
/// every alert; a test keeps the two in step.
fn rules() -> Vec<Rule> {
    vec![
        rule(
            MISSPELLING,
            "Misspelling",
            "A word is not in the dictionary.",
            "A word in a comment, documentation comment, string literal, or prose file was not found in \
                     any configured dictionary or word list. Correct it, or add it to a word list if it is a term \
                     the project uses.",
        ),
        rule(
            CAPITALIZATION,
            "Capitalization",
            "A word is written with the wrong capitalization.",
            "A word is known to the dictionary or a word list under a different capitalization. There is \
                     one right answer rather than a list of guesses, so it is given rather than offered.",
        ),
        rule(
            REPLACE,
            "Configured replacement",
            "A word with a configured replacement was used.",
            "The project's configuration bans this word and names what to write instead. This is not a \
                     spelling mistake but a policy the project has chosen; the fix is the mandated replacement, \
                     not a word list entry.",
        ),
        rule(
            CORRECTION,
            "Known misspelling",
            "A word is a known misspelling of another.",
            "A corpus of typo-and-correction pairs recognizes this word as a misspelling of another. When \
                     the corpus names a single correction it is offered as a fix; when it names several, all are \
                     given and none is chosen, because only the author can say which was meant.",
        ),
        rule(
            FORBIDDEN,
            "Forbidden term",
            "A word the project forbids outright was used.",
            "The project's configuration forbids this word and names no replacement for it, because a term \
                     is forbidden precisely when no single substitute is right. This is a policy the project has \
                     chosen rather than a spelling mistake, and it is never fixed unattended: correcting it is a \
                     separate, explicit decision.",
        ),
        rule(
            LINK,
            "Broken link",
            "A relative link points at a file that does not exist.",
            "A Markdown link names a path relative to the document it appears in, and nothing is there. \
                     Only links within the tree are checked; an absolute URL is never fetched, so this is a \
                     statement about the repository rather than about the network.",
        ),
        rule(
            ANCHOR,
            "Dangling anchor",
            "A link names an anchor the target document does not have.",
            "The document the link points at exists, but has no heading and no explicit HTML anchor \
                     matching the fragment. Headings are slugged the way GitHub slugs them, so a link that \
                     resolves here resolves there.",
        ),
        rule(
            VARIANT,
            "Variant spelling",
            "A word is spelled one way here and another way through the rest of the project.",
            "Both spellings are words, so nothing is misspelled: what is wrong is that the project has drifted, \
             and searching for one spelling now finds only half the occurrences. The spelling reported is the one \
             the project uses less.",
        ),
    ]
}

/// One rule, named and described.
///
/// A constructor rather than seven struct literals: every rule differs in four strings and in
/// nothing else, and the shape repeated seven times is what hides a rule declared at the wrong
/// severity or under the wrong identifier.
fn rule(id: &'static str, name: &'static str, short: &str, full: &str) -> Rule {
    Rule {
        id,
        name,
        short_description: Message { text: String::from(short) },
        full_description: Message { text: String::from(full) },
        default_configuration: Configuration { level: WARNING },
    }
}

/// The run's totals, which SARIF has no place for and a person reading the log still wants.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RunProperties {
    files_checked: usize,
    files_with_findings: usize,
    findings: usize,
    files_failed: usize,
}

/// The tool that produced the run.
#[derive(Debug, Serialize)]
struct Tool {
    driver: Driver,
}

/// The tool's own description of itself.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Driver {
    name: &'static str,
    information_uri: &'static str,
    version: &'static str,
    rules: Vec<Rule>,
}

/// One kind of finding the tool can report.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Rule {
    id: &'static str,
    name: &'static str,
    short_description: Message,
    full_description: Message,
    default_configuration: Configuration,
}

/// A rule's severity when nothing overrides it.
#[derive(Debug, Serialize)]
struct Configuration {
    level: &'static str,
}

/// One thing that went wrong during the run, which is not a finding.
#[derive(Debug, Serialize)]
struct Notification {
    level: &'static str,
    message: Message,
    locations: Vec<Location>,
}

/// One finding.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifResult {
    rule_id: &'static str,
    rule_index: usize,
    level: &'static str,
    message: Message,
    locations: Vec<Location>,
    partial_fingerprints: HashMap<&'static str, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    fixes: Vec<Fix>,
}

/// Any piece of text SARIF shows to a person.
#[derive(Debug, Clone, Serialize)]
struct Message {
    text: String,
}

/// Where a finding is.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Location {
    physical_location: PhysicalLocation,
}

/// A place in an artifact.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PhysicalLocation {
    artifact_location: ArtifactLocation,
    region: Region,
}

/// The artifact itself.
#[derive(Debug, Clone, Serialize)]
struct ArtifactLocation {
    uri: String,
}

/// A run of text within an artifact.
///
/// Defaulting to the first character of the first line is what a notification about a whole file
/// gets: SARIF requires a region to say where it starts, and the file's beginning is the only
/// honest answer when the complaint is that the file could not be read at all.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Region {
    start_line: usize,
    start_column: usize,
    end_column: usize,
    char_offset: usize,
    char_length: usize,
}

impl Default for Region {
    fn default() -> Self {
        Self {
            start_line: 1,
            start_column: 1,
            end_column: 1,
            char_offset: 0,
            char_length: 0,
        }
    }
}

/// A correction a reviewer can apply without leaving the review.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Fix {
    description: Message,
    artifact_changes: Vec<ArtifactChange>,
}

/// The changes a fix makes to one artifact.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ArtifactChange {
    artifact_location: ArtifactLocation,
    replacements: Vec<Replacement>,
}

/// One region replaced by one piece of text.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Replacement {
    deleted_region: Region,
    inserted_content: Content,
}

/// What a replacement writes.
#[derive(Debug, Serialize)]
struct Content {
    text: String,
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::ErrorKind;

    use camino::{Utf8Path, Utf8PathBuf};
    use cargo_spellotron_engine::{Misspelling, SegmentKind, Span};
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::{FINGERPRINT_KEY, SarifReporter, fingerprint};
    use crate::host::{BrokenHost, BufferHost};
    use crate::links::LinkFinding;
    use crate::report::spool::{Operation, with_failure};
    use crate::report::{FileFindings, Finding, Reporter as _, Summary};
    use crate::variants::VariantFinding;

    const SOURCE: &str = "fn main() {\n    // a mispelled word\n}\n";

    fn root() -> Utf8PathBuf {
        Utf8PathBuf::from("/work/app")
    }

    #[test]
    fn regression_sarif_header_write_failures_are_returned_at_each_boundary() {
        let mut complete = BufferHost::new();
        SarifReporter::new(root())
            .finish(&mut complete, Summary::default())
            .expect("complete report");
        let header_end = complete.output().find("      \"tool\": ").expect("header precedes tool");
        for cutoff in 0..header_end {
            let mut host = crate::host::BrokenHost::after(cutoff);
            let error = SarifReporter::new(root())
                .finish(&mut host, Summary::default())
                .expect_err("header output is closed");
            assert_eq!(error.kind(), ErrorKind::BrokenPipe, "cutoff {cutoff}");
        }
    }

    #[test]
    fn the_tool_block_is_indented_and_every_later_write_failure_is_returned() {
        let mut complete = BufferHost::new();
        SarifReporter::new(root())
            .finish(&mut complete, Summary::default())
            .expect("complete report");
        let output = complete.output();
        assert!(
            output.contains("    {\n      \"tool\": {\n        \"driver\": {\n          \"name\": \"spellotron\",\n"),
            "{output}"
        );
        assert!(output.contains("\n        }\n      },\n      \"invocations\": [\n"), "{output}");
        for cutoff in 0..output.len() {
            let mut host = BrokenHost::after(cutoff);
            let error = SarifReporter::new(root())
                .finish(&mut host, Summary::default())
                .expect_err("output is closed inside the log");
            assert_eq!(error.kind(), ErrorKind::BrokenPipe, "cutoff {cutoff}");
        }
    }

    #[test]
    fn regression_sarif_fingerprints_are_published_as_fnv_digest_and_occurrence_ordinal() {
        let source = "café wrold\ncafé wrold\ncafé wrold\n";
        let findings: Vec<_> = source
            .match_indices("wrold")
            .map(|(start, word)| {
                spelling(
                    SegmentKind::Prose,
                    Misspelling::new(word, Span::new(start, start + word.len()), &[]),
                )
            })
            .collect();
        let mut host = BufferHost::new();
        let mut reporter = SarifReporter::new(root());
        reporter
            .file(
                &mut host,
                &FileFindings::new(Utf8Path::new("/work/app/guide.md"), source, &findings),
            )
            .expect("findings spooled");
        reporter.finish(&mut host, Summary::default()).expect("report");
        let parsed: Value = serde_json::from_str(host.output()).expect("SARIF JSON");
        let mut digest = 14_695_981_039_346_656_037u64;
        for byte in b"guide.md\0wrold\0caf\xc3\xa9 wrold" {
            digest = (digest ^ u64::from(*byte)).wrapping_mul(1_099_511_628_211);
        }
        for (ordinal, result) in parsed["runs"][0]["results"].as_array().expect("results").iter().enumerate() {
            assert_eq!(result["partialFingerprints"][FINGERPRINT_KEY], format!("{digest:016x}{ordinal:x}"));
            assert_eq!(result["locations"][0]["physicalLocation"]["region"]["charOffset"], ordinal * 11 + 5);
        }
    }

    fn finding() -> Finding {
        spelling(
            SegmentKind::Comment,
            Misspelling::new("mispelled", Span::new(21, 30), &[String::from("misspelled")]),
        )
    }

    fn ambiguous() -> Finding {
        spelling(
            SegmentKind::Comment,
            Misspelling::new(
                "mispelled",
                Span::new(21, 30),
                &[String::from("misspelled"), String::from("dispelled")],
            ),
        )
    }

    fn spelling(kind: SegmentKind, misspelling: Misspelling) -> Finding {
        Finding::spelling(kind, misspelling)
    }

    /// Runs a report over one file and parses the log, which must be valid JSON.
    fn report(findings: &[Finding], summary: Summary) -> Value {
        let mut host = BufferHost::new();
        let mut reporter = SarifReporter::new(root());

        reporter
            .file(
                &mut host,
                &FileFindings::new(Utf8Path::new("/work/app/src/main.rs"), SOURCE, findings),
            )
            .expect("written");

        reporter.finish(&mut host, summary).expect("written");

        serde_json::from_str(host.output()).expect("the output must be valid JSON")
    }

    #[test]
    fn a_result_is_written_exactly_as_reviewed() {
        let value = report(&[finding()], Summary::default());

        let region = json!({
            "charLength": 9,
            "charOffset": 21,
            "endColumn": 19,
            "startColumn": 10,
            "startLine": 2
        });
        assert_eq!(
            value["runs"][0]["results"][0],
            json!({
                "fixes": [{
                    "artifactChanges": [{
                        "artifactLocation": { "uri": "src/main.rs" },
                        "replacements": [{
                            "deletedRegion": region,
                            "insertedContent": { "text": "misspelled" }
                        }]
                    }],
                    "description": { "text": "Replace `mispelled` with `misspelled`." }
                }],
                "level": "warning",
                "locations": [{
                    "physicalLocation": {
                        "artifactLocation": { "uri": "src/main.rs" },
                        "region": region
                    }
                }],
                "message": { "text": "`mispelled` is not in the dictionary, did you mean: misspelled" },
                "partialFingerprints": { "spellotronWordAndLine/v1": "1c558ce26377e9fd0" },
                "ruleId": "spellotron/misspelling",
                "ruleIndex": 0
            })
        );
    }

    #[test]
    fn a_replacement_less_ban_has_no_sarif_replacement() {
        let value = report(
            &[spelling(
                SegmentKind::Comment,
                Misspelling::flagged("mispelled", Span::new(21, 30), ""),
            )],
            Summary::default(),
        );

        let result = &value["runs"][0]["results"][0];
        assert_eq!(result["ruleId"], "spellotron/replace");
        assert!(result.get("fixes").is_none());
    }

    #[test]
    fn the_log_names_the_schema_and_version_a_consumer_checks_for() {
        let value = report(&[finding()], Summary::default());

        assert_eq!(value["$schema"], "https://json.schemastore.org/sarif-2.1.0.json");
        assert_eq!(value["version"], "2.1.0");
        assert_eq!(value["runs"].as_array().expect("an array").len(), 1);
    }

    #[test]
    fn the_driver_says_what_produced_the_log_and_which_version_of_it() {
        let value = report(&[finding()], Summary::default());
        let driver = &value["runs"][0]["tool"]["driver"];

        assert_eq!(driver["name"], "spellotron");
        assert_eq!(driver["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(driver["informationUri"], env!("CARGO_PKG_REPOSITORY"));
    }

    #[test]
    fn every_kind_of_finding_is_declared_as_a_rule_before_any_result_refers_to_one() {
        let value = report(&[finding()], Summary::default());
        let rules = value["runs"][0]["tool"]["driver"]["rules"].as_array().expect("an array");

        assert_eq!(rules.len(), 8);
        assert_eq!(rules[0]["id"], "spellotron/misspelling");
        assert_eq!(rules[1]["id"], "spellotron/capitalization");
        assert_eq!(rules[2]["id"], "spellotron/replace");
        assert_eq!(rules[3]["id"], "spellotron/correction");
        assert_eq!(rules[4]["id"], "spellotron/forbidden");
        assert_eq!(rules[5]["id"], "spellotron/link");
        assert_eq!(rules[6]["id"], "spellotron/anchor");
        assert_eq!(rules[7]["id"], "spellotron/variant");
        for rule in rules {
            assert!(rule["name"].is_string(), "{rule}");
            assert!(rule["shortDescription"]["text"].is_string(), "{rule}");
            assert!(rule["fullDescription"]["text"].is_string(), "{rule}");
            assert_eq!(rule["defaultConfiguration"]["level"], "warning");
        }
    }

    #[test]
    fn each_reason_indexes_the_rule_that_describes_it() {
        // A `ruleIndex` that points at the wrong entry in the rules array does not fail to parse:
        // it silently labels the alert with another rule's description. The index and the id come
        // from one place, and this keeps that place honest against the array they index into.
        let value = report(
            &[
                finding(),
                spelling(
                    SegmentKind::Comment,
                    Misspelling::miscapitalized("github", Span::new(21, 27), "GitHub"),
                ),
                spelling(
                    SegmentKind::Comment,
                    Misspelling::flagged("whitelist", Span::new(21, 30), "allowlist"),
                ),
                spelling(
                    SegmentKind::Comment,
                    Misspelling::corrected("recieve", Span::new(21, 28), &[String::from("receive")]),
                ),
            ],
            Summary::default(),
        );

        let rules = value["runs"][0]["tool"]["driver"]["rules"].as_array().expect("an array");
        let results = value["runs"][0]["results"].as_array().expect("an array");

        for result in results {
            let index = usize::try_from(result["ruleIndex"].as_u64().expect("an index")).expect("a rule index");
            assert_eq!(result["ruleId"], rules[index]["id"], "result {result} does not index its own rule");
        }
    }

    #[test]
    fn a_finding_points_at_a_repository_relative_path_and_a_one_based_region() {
        let value = report(&[finding()], Summary::default());
        let result = &value["runs"][0]["results"][0];
        let region = &result["locations"][0]["physicalLocation"]["region"];

        assert_eq!(result["ruleId"], "spellotron/misspelling");
        assert_eq!(result["ruleIndex"], 0);
        assert_eq!(result["level"], "warning");
        assert_eq!(result["locations"][0]["physicalLocation"]["artifactLocation"]["uri"], "src/main.rs");
        assert_eq!(region["startLine"], 2);
        assert_eq!(region["startColumn"], 10);
        assert_eq!(region["endColumn"], 19);
        assert_eq!(region["charOffset"], 21);
        assert_eq!(region["charLength"], 9);
    }

    #[test]
    fn a_region_is_measured_in_characters_rather_than_bytes() {
        // The reason `charOffset` is computed rather than taken from the span: the span is in
        // bytes, and one accented character ahead of the word puts the two one apart.
        let source = "// caf\u{e9} mispelled\n";
        let mut host = BufferHost::new();
        let mut reporter = SarifReporter::new(root());

        reporter
            .file(
                &mut host,
                &FileFindings::new(
                    Utf8Path::new("/work/app/src/main.rs"),
                    source,
                    &[spelling(SegmentKind::Comment, Misspelling::new("mispelled", Span::new(9, 18), &[]))],
                ),
            )
            .expect("written");
        reporter.finish(&mut host, Summary::default()).expect("written");

        let value: Value = serde_json::from_str(host.output()).expect("valid JSON");
        let region = &value["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["region"];

        assert_eq!(region["charOffset"], 8, "the byte offset is 9 and the character offset is 8");
        assert_eq!(region["startColumn"], 9);
        assert_eq!(region["endColumn"], 18);
    }

    #[test]
    fn the_message_of_a_misspelling_carries_the_word_and_what_to_write_instead() {
        let value = report(&[finding()], Summary::default());

        assert_eq!(
            value["runs"][0]["results"][0]["message"]["text"],
            "`mispelled` is not in the dictionary, did you mean: misspelled"
        );
    }

    #[test]
    fn a_misspelling_with_nothing_to_suggest_says_only_what_is_wrong() {
        let finding = spelling(SegmentKind::Comment, Misspelling::new("mispelled", Span::new(21, 30), &[]));

        let value = report(&[finding], Summary::default());

        assert_eq!(
            value["runs"][0]["results"][0]["message"]["text"],
            "`mispelled` is not in the dictionary"
        );
    }

    #[test]
    fn a_broken_link_is_reported_under_its_own_rule() {
        let finding = Finding::link(LinkFinding::missing_target(
            "docs/MANUAL.md",
            Span::new(21, 30),
            vec![String::from("MANUAL.md")],
        ));

        let value = report(&[finding], Summary::default());
        let result = &value["runs"][0]["results"][0];

        assert_eq!(result["ruleId"], "spellotron/link");
        assert_eq!(result["ruleIndex"], 5);
        assert_eq!(
            result["message"]["text"],
            "`docs/MANUAL.md` is a link to a file that does not exist, did you mean: MANUAL.md"
        );
    }

    #[test]
    fn a_word_spelled_two_ways_is_reported_under_its_own_rule() {
        let finding = Finding::variant(
            SegmentKind::Prose,
            VariantFinding::new(
                "catalogue",
                Span::new(4, 13),
                "catalog",
                String::from("the project writes `catalog` 37 times, first at src/lib.rs:4"),
            ),
        );

        let value = report(&[finding], Summary::default());
        let result = &value["runs"][0]["results"][0];

        assert_eq!(result["ruleId"], "spellotron/variant");
        assert_eq!(result["ruleIndex"], 7);
        assert_eq!(
            result["message"]["text"],
            "`catalogue` is the spelling this project uses less: the project writes `catalog` 37 times, first at \
             src/lib.rs:4"
        );
    }

    #[test]
    fn a_dangling_anchor_is_reported_under_its_own_rule() {
        let finding = Finding::link(LinkFinding::missing_anchor("a.md#gone", Span::new(21, 30), Vec::new()));

        let value = report(&[finding], Summary::default());
        let result = &value["runs"][0]["results"][0];

        assert_eq!(result["ruleId"], "spellotron/anchor");
        assert_eq!(result["ruleIndex"], 6);
        assert_eq!(
            result["message"]["text"],
            "`a.md#gone` is a link to an anchor that file does not have"
        );
    }

    #[test]
    fn a_capitalization_finding_is_reported_under_its_own_rule() {
        let finding = spelling(
            SegmentKind::Comment,
            Misspelling::miscapitalized("github", Span::new(21, 27), "GitHub"),
        );

        let value = report(&[finding], Summary::default());
        let result = &value["runs"][0]["results"][0];

        assert_eq!(result["ruleId"], "spellotron/capitalization");
        assert_eq!(result["ruleIndex"], 1);
        assert_eq!(result["message"]["text"], "`github` is written `GitHub`");
        assert_eq!(
            result["fixes"][0]["artifactChanges"][0]["replacements"][0]["insertedContent"]["text"],
            "GitHub"
        );
    }

    #[test]
    fn a_replacement_is_reported_under_its_own_rule() {
        let finding = spelling(
            SegmentKind::Comment,
            Misspelling::flagged("whitelist", Span::new(21, 30), "allowlist"),
        );

        let value = report(&[finding], Summary::default());
        let result = &value["runs"][0]["results"][0];

        assert_eq!(result["ruleId"], "spellotron/replace");
        assert_eq!(result["ruleIndex"], 2);
        assert_eq!(result["message"]["text"], "use `allowlist` instead of `whitelist`");
        assert_eq!(
            result["fixes"][0]["artifactChanges"][0]["replacements"][0]["insertedContent"]["text"],
            "allowlist"
        );
    }

    #[test]
    fn a_forbidden_term_is_reported_under_its_own_rule_with_no_fix() {
        let finding = spelling(SegmentKind::Comment, Misspelling::forbidden("master", Span::new(21, 27)));

        let value = report(&[finding], Summary::default());
        let result = &value["runs"][0]["results"][0];

        assert_eq!(result["ruleId"], "spellotron/forbidden");
        assert_eq!(result["ruleIndex"], 4);
        assert_eq!(result["message"]["text"], "`master` is forbidden by this project");
        assert!(result["fixes"].is_null(), "a forbidden term offers no fix: {result}");
    }

    #[test]
    fn a_known_misspelling_with_one_correction_is_reported_under_its_rule_and_can_be_fixed() {
        let finding = spelling(
            SegmentKind::Comment,
            Misspelling::corrected("recieve", Span::new(21, 28), &[String::from("receive")]),
        );

        let value = report(&[finding], Summary::default());
        let result = &value["runs"][0]["results"][0];

        assert_eq!(result["ruleId"], "spellotron/correction");
        assert_eq!(result["ruleIndex"], 3);
        assert_eq!(result["message"]["text"], "`recieve` is a known misspelling of `receive`");
        assert_eq!(
            result["fixes"][0]["artifactChanges"][0]["replacements"][0]["insertedContent"]["text"],
            "receive"
        );
    }

    #[test]
    fn a_known_misspelling_of_two_words_offers_both_in_its_message_and_no_fix() {
        let finding = spelling(
            SegmentKind::Comment,
            Misspelling::corrected("aache", Span::new(21, 26), &[String::from("ache"), String::from("cache")]),
        );

        let value = report(&[finding], Summary::default());
        let result = &value["runs"][0]["results"][0];

        assert_eq!(result["ruleId"], "spellotron/correction");
        assert_eq!(
            result["message"]["text"],
            "`aache` is a known misspelling; did you mean one of: ache, cache"
        );
        assert!(result.get("fixes").is_none());
    }

    #[test]
    fn a_finding_with_one_suggestion_carries_a_fix_the_reviewer_can_apply() {
        let value = report(&[finding()], Summary::default());
        let replacement = &value["runs"][0]["results"][0]["fixes"][0]["artifactChanges"][0]["replacements"][0];

        assert_eq!(
            value["runs"][0]["results"][0]["fixes"][0]["artifactChanges"][0]["artifactLocation"]["uri"],
            "src/main.rs"
        );
        assert_eq!(replacement["insertedContent"]["text"], "misspelled");
        assert_eq!(replacement["deletedRegion"]["startLine"], 2);
        assert_eq!(replacement["deletedRegion"]["startColumn"], 10);
        assert_eq!(replacement["deletedRegion"]["endColumn"], 19);
    }

    #[test]
    fn a_finding_with_several_suggestions_offers_no_fix_at_all() {
        // One click away from being committed is the wrong place to guess.
        let value = report(&[ambiguous()], Summary::default());

        assert!(value["runs"][0]["results"][0].get("fixes").is_none());
    }

    #[test]
    fn a_finding_with_no_suggestion_offers_no_fix_either() {
        let finding = spelling(SegmentKind::Comment, Misspelling::new("mispelled", Span::new(21, 30), &[]));

        let value = report(&[finding], Summary::default());

        assert!(value["runs"][0]["results"][0].get("fixes").is_none());
    }

    #[test]
    fn a_fingerprint_survives_the_finding_moving_down_the_file() {
        // The whole reason for a partial fingerprint: adding a paragraph above a misspelling must
        // not re-alert on it.
        let mut host = BufferHost::new();
        let mut reporter = SarifReporter::new(root());

        let moved = "\n\n\n\nfn main() {\n    // a mispelled word\n}\n";
        let offset = moved.find("mispelled").expect("the word is there");

        reporter
            .file(
                &mut host,
                &FileFindings::new(
                    Utf8Path::new("/work/app/src/main.rs"),
                    moved,
                    &[spelling(
                        SegmentKind::Comment,
                        Misspelling::new("mispelled", Span::new(offset, offset + 9), &[String::from("misspelled")]),
                    )],
                ),
            )
            .expect("written");
        reporter.finish(&mut host, Summary::default()).expect("written");

        let after: Value = serde_json::from_str(host.output()).expect("valid JSON");
        let before = report(&[finding()], Summary::default());

        assert_eq!(
            before["runs"][0]["results"][0]["partialFingerprints"][FINGERPRINT_KEY],
            after["runs"][0]["results"][0]["partialFingerprints"][FINGERPRINT_KEY]
        );
        assert_ne!(
            before["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["region"]["startLine"],
            after["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["region"]["startLine"]
        );
    }

    #[test]
    fn two_identical_findings_in_one_file_stay_two_findings() {
        let source = "// a mispelled word\n// a mispelled word\n";
        let mut host = BufferHost::new();
        let mut reporter = SarifReporter::new(root());

        reporter
            .file(
                &mut host,
                &FileFindings::new(
                    Utf8Path::new("/work/app/src/main.rs"),
                    source,
                    &[
                        spelling(SegmentKind::Comment, Misspelling::new("mispelled", Span::new(5, 14), &[])),
                        spelling(SegmentKind::Comment, Misspelling::new("mispelled", Span::new(25, 34), &[])),
                    ],
                ),
            )
            .expect("written");
        reporter.finish(&mut host, Summary::default()).expect("written");

        let value: Value = serde_json::from_str(host.output()).expect("valid JSON");
        let results = value["runs"][0]["results"].as_array().expect("an array");

        assert_eq!(results.len(), 2);
        assert_ne!(
            results[0]["partialFingerprints"][FINGERPRINT_KEY],
            results[1]["partialFingerprints"][FINGERPRINT_KEY]
        );
    }

    #[test]
    fn a_fingerprint_tells_two_different_words_apart() {
        assert_ne!(
            fingerprint("src/main.rs", "mispelled", "// a mispelled word"),
            fingerprint("src/main.rs", "wrold", "// a mispelled word")
        );
        assert_ne!(
            fingerprint("src/main.rs", "mispelled", "// a mispelled word"),
            fingerprint("src/other.rs", "mispelled", "// a mispelled word")
        );
    }

    #[test]
    fn a_fingerprint_ignores_the_indentation_of_the_line_it_came_from() {
        // Reindenting a block is not a new finding, and a fingerprint that says otherwise makes a
        // formatting change look like a hundred fresh alerts.
        assert_eq!(
            fingerprint("src/main.rs", "mispelled", "// a mispelled word"),
            fingerprint("src/main.rs", "mispelled", "        // a mispelled word")
        );
    }

    #[test]
    fn fingerprints_are_pinned_to_the_values_already_published() {
        // These values identify alerts in other people's repositories. Changing either literal
        // makes every existing alert appear new.
        assert_eq!(
            fingerprint("src/main.rs", "mispelled", "// a mispelled word"),
            0x1c55_8ce2_6377_e9fd
        );
        assert_eq!(fingerprint("docs/guide.md", "wrold", "The wrold turns."), 0x3934_d5c7_633a_07cf);
    }

    #[test]
    fn a_file_with_nothing_wrong_contributes_no_results() {
        let value = report(&[], Summary::default());

        assert_eq!(value["runs"][0]["results"].as_array().expect("an array").len(), 0);
    }

    #[test]
    fn a_run_that_found_nothing_still_produces_a_log() {
        // A consumer must not have to tell "no output" from "the tool crashed", and an upload step
        // handed nothing at all fails.
        let value = report(&[], Summary::default());

        assert_eq!(value["version"], "2.1.0");
        assert!(value["runs"][0]["tool"]["driver"]["rules"].is_array());
        assert!(value["runs"][0]["invocations"][0]["executionSuccessful"].as_bool().expect("a flag"));
    }

    #[test]
    fn an_incomplete_run_is_marked_unsuccessful() {
        let summary = Summary {
            files_failed: 1,
            ..Summary::default()
        };

        let value = report(&[], summary);

        assert_eq!(value["runs"][0]["invocations"][0]["executionSuccessful"], false);
    }

    #[test]
    fn a_file_that_could_not_be_read_is_a_notification_rather_than_a_result() {
        // Reporting it as a result would have a code scanning service alert on it as a
        // misspelling, and dismissing it would then dismiss a real problem.
        let mut host = BufferHost::new();
        let mut reporter = SarifReporter::new(root());

        reporter
            .failure(&mut host, Utf8Path::new("/work/app/src/broken.rs"), "not valid UTF-8")
            .expect("written");
        reporter.finish(&mut host, Summary::default()).expect("written");

        let value: Value = serde_json::from_str(host.output()).expect("valid JSON");
        let notification = &value["runs"][0]["invocations"][0]["toolExecutionNotifications"][0];

        assert_eq!(value["runs"][0]["results"].as_array().expect("an array").len(), 0);
        assert_eq!(notification["level"], "error");
        assert_eq!(notification["message"]["text"], "not valid UTF-8");
        assert_eq!(
            notification["locations"][0]["physicalLocation"]["artifactLocation"]["uri"],
            "src/broken.rs"
        );
    }

    #[test]
    fn the_run_carries_the_totals_a_person_reading_the_log_would_want() {
        let summary = Summary {
            files_checked: 4,
            files_with_findings: 1,
            findings: 1,
            ..Summary::default()
        };

        let value = report(&[finding()], summary);

        assert_eq!(value["runs"][0]["properties"]["filesChecked"], 4);
        assert_eq!(value["runs"][0]["properties"]["filesWithFindings"], 1);
        assert_eq!(value["runs"][0]["properties"]["findings"], 1);
    }

    #[test]
    fn nothing_is_written_until_the_report_is_finished() {
        // The log has to be one JSON value, so a partial write would be unparseable.
        let mut host = BufferHost::new();
        let mut reporter = SarifReporter::new(root());

        reporter
            .file(
                &mut host,
                &FileFindings::new(Utf8Path::new("/work/app/src/main.rs"), SOURCE, &[finding()]),
            )
            .expect("written");

        assert_eq!(host.output(), "");
    }

    #[test]
    fn a_log_that_cannot_be_written_says_so() {
        let mut host = BrokenHost::new();
        let mut reporter = SarifReporter::new(root());

        let error = reporter
            .finish(&mut host, Summary::default())
            .expect_err("a closed pipe is a failure");

        assert_eq!(error.kind(), ErrorKind::BrokenPipe);
    }

    #[test]
    fn every_spill_failure_prevents_a_falsely_complete_sarif_log() {
        for operation in [
            Operation::CreateDirectory,
            Operation::CreateTemp,
            Operation::Write,
            Operation::Flush,
            Operation::Sync,
            Operation::Seek,
            Operation::Read,
        ] {
            let guard = TempDir::new().expect("temporary directory");
            let directory = Utf8PathBuf::from_path_buf(guard.path().join("spool")).expect("UTF-8 path");

            with_failure(directory.clone(), operation, || {
                let mut host = BufferHost::new();
                let mut reporter = SarifReporter::for_spool_failure(root(), operation == Operation::Sync);
                let found = finding();
                let result = reporter.file(
                    &mut host,
                    &FileFindings::new(Utf8Path::new("/work/app/src/main.rs"), SOURCE, &[found]),
                );
                let error = match operation {
                    Operation::CreateDirectory | Operation::CreateTemp | Operation::Write => result.expect_err("spilling fails"),
                    _ => {
                        result.expect("spilled");
                        reporter.finish(&mut host, Summary::default()).expect_err("spool replay fails")
                    }
                };

                assert_eq!(error.kind(), ErrorKind::StorageFull);
                assert_eq!(error.to_string(), format!("injected {operation:?} failure"));
                assert!(host.output().is_empty() || serde_json::from_str::<Value>(host.output()).is_err());
            });

            let entries = fs::read_dir(&directory)
                .map(|entries| entries.flatten().count())
                .unwrap_or_default();
            assert_eq!(entries, 0, "{operation:?} left a named spill file");
        }
    }

    const NESTED_TAIL: &str = r#"      "invocations": [
        {
          "executionSuccessful": false,
          "toolExecutionNotifications": [
            {
              "level": "error",
              "message": {
                "text": "not valid UTF-8"
              },
              "locations": [
                {
                  "physicalLocation": {
                    "artifactLocation": {
                      "uri": "src/broken.rs"
                    },
                    "region": {
                      "startLine": 1,
                      "startColumn": 1,
                      "endColumn": 1,
                      "charOffset": 0,
                      "charLength": 0
                    }
                  }
                }
              ]
            }
          ]
        }
      ],
      "results": [
        {
          "ruleId": "spellotron/misspelling",
          "ruleIndex": 0,
          "level": "warning",
          "message": {
            "text": "`mispelled` is not in the dictionary, did you mean: misspelled"
          },
          "locations": [
            {
              "physicalLocation": {
                "artifactLocation": {
                  "uri": "src/main.rs"
                },
                "region": {
                  "startLine": 2,
                  "startColumn": 10,
                  "endColumn": 19,
                  "charOffset": 21,
                  "charLength": 9
                }
              }
            }
          ],
          "partialFingerprints": {
            "spellotronWordAndLine/v1": "1c558ce26377e9fd0"
          },
          "fixes": [
            {
              "description": {
                "text": "Replace `mispelled` with `misspelled`."
              },
              "artifactChanges": [
                {
                  "artifactLocation": {
                    "uri": "src/main.rs"
                  },
                  "replacements": [
                    {
                      "deletedRegion": {
                        "startLine": 2,
                        "startColumn": 10,
                        "endColumn": 19,
                        "charOffset": 21,
                        "charLength": 9
                      },
                      "insertedContent": {
                        "text": "misspelled"
                      }
                    }
                  ]
                }
              ]
            }
          ]
        }
      ],
      "properties": {
        "filesChecked": 2,
        "filesWithFindings": 1,
        "findings": 1,
        "filesFailed": 1
      }
    }
  ]
}
"#;

    #[test]
    fn notifications_results_and_properties_are_nested_at_their_exact_depths() {
        let mut host = BufferHost::new();
        let mut reporter = SarifReporter::new(root());
        reporter
            .file(
                &mut host,
                &FileFindings::new(Utf8Path::new("/work/app/src/main.rs"), SOURCE, &[finding()]),
            )
            .expect("written");
        reporter
            .failure(&mut host, Utf8Path::new("/work/app/src/broken.rs"), "not valid UTF-8")
            .expect("written");
        let summary = Summary {
            files_checked: 2,
            files_with_findings: 1,
            findings: 1,
            files_failed: 1,
        };
        reporter.finish(&mut host, summary).expect("written");

        let output = host.output();
        let tail = &output[output.find("      \"invocations\": [").expect("the invocations follow the tool")..];
        assert_eq!(tail, NESTED_TAIL);
    }
}
