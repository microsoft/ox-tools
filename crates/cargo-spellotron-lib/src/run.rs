// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::num::NonZero;
use core::ops::Range;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::sync::Arc;
use std::{process, thread};

use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::{
    CheckOptions, CheckScratch, Diagnostic, Language, Misspelling, Segment, SegmentKind, Span, Suppressions, Word, WordChecker,
    extract_into,
};
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};

use crate::baseline::Baseline;
use crate::config::Config;
use crate::diff::Diff;
#[cfg(test)]
use crate::discover::language_for;
use crate::findings_cache::{CacheKey, FindingsCache, LinkStates, Lookup};
use crate::host::Host;
use crate::profile::{Profile, Resolved};
use crate::project_root::ProjectRoot;
use crate::report::{FileFindings, Finding, FindingReason, LineIndex, Reporter, Summary};
use crate::variants::{VariantFinding, Variants};
use crate::vocabulary::{TallyLines, Vocabulary, WordCounts, WordTally, merge, merge_tallies};
use crate::{Error, links, patterns, sanitize, views};

/// Largest explicit worker count accepted by command entry points.
pub(crate) const MAX_JOBS: usize = 64;

/// A word observed during checking, captured for deferred variant resolution.
///
/// When the fused pipeline is active, vocabulary is not yet available during checking. Every
/// admitted, non-suppressed word is recorded as a minimal observation so that variant findings can
/// be resolved after the whole-tree vocabulary is complete — without re-extracting, re-tokenizing,
/// or re-checking any file. The word itself is read back from the source through its span, so the
/// finding reports it exactly as written.
struct WordObservation {
    span: Span,
    kind: SegmentKind,
}

/// The most source the checks waiting to be reported may hold in memory at once.
///
/// At least as large as [`MAX_FILE_BYTES`], so a pipeline holding nothing always admits the next file.
pub(crate) const MAX_RETAINED_BYTES: u64 = 512 * 1024 * 1024;

/// Maximum source size checked as one file.
pub(crate) const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;

const _: () = assert!(
    MAX_FILE_BYTES <= MAX_RETAINED_BYTES,
    "an empty pipeline must admit any checkable file"
);

/// Checks the text of one file that has already been read.
///
/// Taking the source rather than the path is what lets an editor check a buffer that has not been
/// saved, and lets the tests state their input directly instead of through a temporary directory.
pub(crate) fn check_source(
    checker: &WordChecker,
    config: &Config,
    language: Language,
    source: &str,
    out: &mut Vec<Finding>,
) -> Result<(), Error> {
    let ignores = patterns::Ignores::compile(&config.skip_patterns)?;
    let mut scratch = WorkerScratch::default();
    let from = out.len();

    // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "check_source passes path=None into SourceChecker::check. The only Err-returning operation in that checker is views::extract_view, behind path.and_then(view_for); it is unreachable with None. Pattern compilation errors are propagated before this call.")]
    SourceChecker {
        checker,
        config,
        resolved: None,
        ignores: &ignores,
        vocabulary: None,
        fuse_observations:
        // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "check_source passes path=None, and SourceChecker computes fuse=self.fuse_observations && path.is_some(). Replacing its false argument with true still leaves fuse=false. Its fresh scratch is not externally retained.")]
        false,
    }
    .check(None, language, source, &mut scratch, out)
    .map_err(|detail| Error::Setting {
        key: String::from(
            // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, tag = "equivalent", reason = "check_source passes path=None, so SourceChecker::check never returns Err: its only fallible step, views::extract_view, sits behind path.and_then(view_for). This error key is never constructed.")]
            "check",
        ),
        detail,
    })?;

    // #[gamma::skip(call.replace_with_default, stmt.delete_call, tag = "equivalent", reason = "With no vocabulary and no links, every finding appended here comes from the engine's diagnostics, which check_document_segments_into already sorts by span and precedence and deduplicates by span, and the ignore filter keeps that order; arbitrating them again changes nothing.")]
    arbitrate(out, from);

    Ok(())
}

#[derive(Default)]
pub(crate) struct EditorScratch {
    worker: WorkerScratch,
    findings: Vec<Finding>,

    #[cfg(test)]
    error_next: bool,
}

impl EditorScratch {
    pub(crate) fn clear(&mut self) {
        self.worker.clear();
        self.findings.clear();
    }

    // #[gamma::skip(fn_value.unit, stmt.delete_call, stmt.delete_assign, tag = "performance-only", reason = "Every check and hover clears the buffers it reads, and the engine clears its own scratch for each segment, so resetting only releases capacity.")]
    pub(crate) fn reset(&mut self) {
        self.worker.reset();
        self.findings = Vec::new();
    }

    pub(crate) fn check(&mut self, resolved: &Resolved, path: &Utf8Path, language: Language, source: &str) -> Result<&[Finding], Error> {
        self.clear();

        #[cfg(test)]
        if core::mem::take(&mut self.error_next) {
            return Err(Error::Setting {
                key: String::from("options.skip-patterns"),
                detail: String::from("injected editor check failure"),
            });
        }

        // A structured buffer a view selects is checked through that view. A parse failure here is
        // the ordinary transient state of a document being edited, so it yields no findings rather
        // than a diagnostic of its own; the editor rechecks on the next keystroke, when it parses.
        let outcome = SourceChecker {
            checker: resolved.checker()?,
            config: &resolved.config,
            resolved: Some(resolved),
            ignores: resolved.ignores()?,
            vocabulary: None,
            fuse_observations: false,
        }
        .check(Some(path), language, source, &mut self.worker, &mut self.findings);

        // #[gamma::skip(cond.always_false, stmt.delete_call, tag = "equivalent", reason = "SourceChecker::check fails only at views::extract_view, before it appends to findings, and check() clears findings on entry, so on failure findings is already empty and arbitrating it returns the same empty slice.")]
        if outcome.is_err() {
            self.findings.clear();
            return Ok(&self.findings);
        }

        // #[gamma::skip(call.replace_with_default, stmt.delete_call, tag = "equivalent", reason = "An editor check has no vocabulary and checks no links, so findings holds only the engine's diagnostics, which check_document_segments_into already sorts by span and precedence and deduplicates by span, and the ignore filter keeps that order; arbitrating them again changes nothing.")]
        arbitrate(&mut self.findings, 0);

        Ok(&self.findings)
    }

    /// The bytes of the checked word at `offset`, or `None` when no checked word sits there.
    ///
    /// The same segments a check reads are extracted the same way — a view's typed spans where one
    /// selects the file, the lexical scanner otherwise — and only the segment kinds the
    /// configuration checks are looked in, so a word in code the checker never reads has no hover.
    /// The token is found by the same tokenizer the check uses, so the span an editor highlights is
    /// exactly the span a diagnostic would have covered.
    ///
    /// A view that cannot parse the half-typed document yields no word rather than an error, the
    /// same transient nothing a check yields, because the editor asks again on the next keystroke.
    pub(crate) fn word_at(
        &mut self,
        resolved: &Resolved,
        path: &Utf8Path,
        language: Language,
        source: &str,
        offset: usize,
    ) -> Option<Span> {
        self.clear();

        let config = &resolved.config;
        let checker = resolved.checker().ok()?;

        let WorkerScratch {
            name_misspellings,
            name_suggestions,
            view_segments,
            ..
        } = &mut self.worker;
        // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "self.clear() above runs WorkerScratch::clear, which already empties view_segments.")]
        view_segments.clear();

        match views::view_for(&config.views, resolved.relative(path), language) {
            Some((rule, format)) => {
                // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "extract_view leaves no segments behind when it fails, so continuing past a failed extraction iterates nothing and still returns None.")]
                if views::extract_view(rule, format, source, view_segments).is_err() {
                    return None;
                }
            }
            None => extract_into(language, source, view_segments),
        }

        // #[gamma::skip(loop.continue_to_break, tag = "equivalent", reason = "Every segment was just extracted from this same source, so Segment::text always lands on character boundaries and the else branch is unreachable.")]
        for &segment in view_segments.iter().filter(|segment| {
            // #[gamma::skip(logical.and_remove_left, tag = "performance-only", reason = "A word lies inside its segment, so a segment that does not contain the offset yields no word containing it; tokenizing it anyway only costs time.")]
            segment.span().contains(offset) && config.checks(segment.kind())
        }) {
            let Some(text) = segment.text(source) else {
                continue;
            };

            let mut words: Vec<Word<'_>> = Vec::new();
            checker.check_into(text, segment.span().start, name_misspellings, &mut words, name_suggestions);

            if let Some(word) = words.iter().find(|word| word.span().start <= offset && offset < word.span().end) {
                return Some(word.span());
            }
        }

        None
    }

    #[cfg(test)]
    pub(crate) const fn error_next(&mut self) {
        self.error_next = true;
    }
}

type CacheKeyFn<'a> = dyn FnMut(&CacheKey, Option<&LinkStates>) -> io::Result<String> + 'a;

struct SourceChecker<'a> {
    checker: &'a WordChecker,
    config: &'a Config,
    /// The settings `config` came from, whose project root view globs are matched relative to.
    resolved: Option<&'a Resolved>,
    ignores: &'a patterns::Ignores,
    vocabulary: Option<&'a Vocabulary>,
    /// When true, the check captures word observations and word tallies into scratch for deferred
    /// variant resolution. This is the fused pipeline: vocabulary is not yet available, so variant
    /// findings cannot be produced inline; instead every admitted word is recorded and resolved
    /// after the whole-tree vocabulary is complete.
    fuse_observations: bool,
}

impl SourceChecker<'_> {
    /// Appends the findings for `source` to `out` without arbitrating them, so that a caller adding
    /// link findings arbitrates everything once.
    fn check(
        &self,
        path: Option<&Utf8Path>,
        language: Language,
        source: &str,
        scratch: &mut WorkerScratch,
        out: &mut Vec<Finding>,
    ) -> Result<(), String> {
        let ignored_ranges = self.ignores.matches(source);
        let variants = self
            .vocabulary
            .filter(|_vocabulary| self.config.report_english_variants)
            .map(Vocabulary::variants)
            .filter(|variants| !variants.is_empty());
        let options = CheckOptions::new(&self.config.segments)
            .with_replacements(&self.config.replacements)
            .with_forbidden(&self.config.forbidden)
            .sic_suppression(self.config.sic_suppression);
        scratch.variant_findings.clear();
        scratch.view_segments.clear();

        // A view that selects this file replaces the lexical scanner for it, extracting typed
        // spans from the structured document. A malformed selected document produces no segments
        // and a visible failure, so it is never mistaken for a clean file; everything downstream is
        // the ordinary pipeline over whatever spans were produced.
        let view = path.and_then(|path| {
            let path = self.resolved.map_or(path, |resolved| resolved.relative(path));
            views::view_for(&self.config.views, path, language)
        });
        if let Some((rule, format)) = view {
            views::extract_view(rule, format, source, &mut scratch.view_segments).map_err(views::ViewError::into_message)?;
        } else {
            extract_into(language, source, &mut scratch.view_segments);
        }

        // When fusing, capture every admitted word as a minimal observation for deferred variant
        // resolution, and tally it for vocabulary construction — both from the same callback the
        // checker already invokes, avoiding any separate extraction/tokenization/rechecking.
        let fuse =
        // #[gamma::skip(logical.and_remove_right, tag = "equivalent", reason = "Every production call enabling fuse_observations comes from check_resolved_file_with_fused and supplies Some(path). The only path=None call is check_source, which always sets fuse_observations=false. Dropping path.is_some from the conjunction therefore changes no reachable call.")]
        self.fuse_observations && path.is_some();
        let mut tally_lines = fuse.then(|| TallyLines::new(source));

        let WorkerScratch {
            check,
            diagnostics,
            variant_findings,
            view_segments,
            word_tally,
            observations,
            ..
        } = scratch;

        // #[gamma::skip(cond.always_false, cond.always_true, cond.negate, stmt.delete_call, tag = "equivalent", reason = "Only fused checks write scratch.observations, and check_one takes the vector after each fused file while a caught panic resets the scratch, so it is already empty whenever this runs and clearing it, or not, on either kind of check changes nothing.")]
        if fuse {
            observations.clear();
        }

        self.checker
            .check_document_segments_into(source, view_segments, options, check, diagnostics, |kind, word| {
                if fuse {
                    if let (Some(path), Some(lines)) = (path, tally_lines.as_mut()) {
                        word_tally.observe(word.text(), word.span().start, path, lines);
                    }
                    observations.push(WordObservation { span: word.span(), kind });
                }
                if let Some(finding) = variant_finding(self.checker, variants, word.text(), word.span(), |span| {
                    covered(&ignored_ranges, span)
                }) {
                    variant_findings.push(Finding::variant(kind, finding));
                }
            });
        out.extend(
            diagnostics
                .drain(..)
                .filter(|diagnostic| !covered(&ignored_ranges, diagnostic.span()))
                .map(|diagnostic| Finding::spelling(diagnostic.kind(), diagnostic.into_misspelling())),
        );
        out.append(variant_findings);

        Ok(())
    }
}

fn variant_finding(
    checker: &WordChecker,
    variants: Option<&Variants>,
    word: &str,
    span: Span,
    covered: impl FnOnce(Span) -> bool,
) -> Option<VariantFinding> {
    let preferred = variants?.preferred(word)?;

    if covered(span) || !checker.accepts(word) || !checker.accepts(&preferred.word) {
        return None;
    }

    let note = format!(
        "the project writes `{}` {} time{}, first at {}:{}",
        preferred.word,
        preferred.count,
        plural_s(preferred.count),
        preferred.first.path,
        preferred.first.line
    );

    Some(VariantFinding::new(word, span, &preferred.word, note))
}

const fn plural_s(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// Resolves competing findings before any caller can construct overlapping edits.
///
/// A ban is explicit project policy and wins over the remaining spelling findings. A forbidden
/// term is the same kind of policy and wins over everything but a configured replacement, so a
/// word that is both forbidden and a minority variant is reported as forbidden. Other collisions
/// use the stable reason order for deterministic behavior.
pub(crate) fn arbitrate(findings: &mut Vec<Finding>, from: usize) {
    let mut added: Vec<Finding> = findings.drain(from..).collect();

    added.sort_by_key(arbitration_key);
    added.dedup_by(|right, left| right.span() == left.span());
    findings.extend(added);
}

/// Arbitrates the findings appended after `from` into findings that are already arbitrated.
///
/// Gives the same result as arbitrating the whole vector, without draining it: once the appended
/// findings are arbitrated, both runs are in arbitration order and the stable sort only merges them.
// #[gamma::skip(parameter.default_shadow, call.replace_with_default, stmt.delete_call, expr.increment, tag = "equivalent", reason = "The stable sort and span dedup over the whole vector that follow decide the result alone: at each span they keep the finding whose reason precedence wins, the earliest on a tie, whichever part of the vector was arbitrated first. The only caller passes from < findings.len(), so from + 1 never drains out of range.")]
fn arbitrate_into(findings: &mut Vec<Finding>, from: usize) {
    arbitrate(findings, from);
    findings.sort_by_key(arbitration_key);
    findings.dedup_by(|right, left| right.span() == left.span());
}

fn arbitration_key(finding: &Finding) -> (usize, usize, u8) {
    let span = finding.span();
    (span.start, span.end, reason_precedence(finding.reason()))
}

/// The order competing findings at one span are resolved in, lowest winning.
///
/// A configured replacement and a forbidden term are project policy and come first; the remaining
/// order preserves the historical resolution of the spelling reasons so that adding a policy reason
/// changed nothing for the findings already in use.
const fn reason_precedence(reason: FindingReason) -> u8 {
    match reason {
        FindingReason::Replacement => 0,
        FindingReason::Forbidden => 1,
        FindingReason::Unknown => 2,
        FindingReason::Capitalization => 3,
        FindingReason::Correction => 5,
        FindingReason::Link => 6,
        FindingReason::Anchor => 7,
        FindingReason::Variant => 8,
    }
}

/// Whether `span` lies within any stretch a skip pattern covered.
///
/// Overlap rather than containment: a pattern matching part of a word is describing text the word
/// belongs to, and reporting the half that stuck out would be noise of a different shape.
///
/// `ignored` is sorted and disjoint, as [`patterns::Ignores::matches`] returns it, so the only candidate is the
/// first stretch ending after `span` starts.
fn covered(ignored: &[Range<usize>], span: Span) -> bool {
    let first = ignored.partition_point(|range| range.end <= span.start);
    ignored.get(first).is_some_and(|range| range.start < span.end)
}

/// Reads and checks one file.
///
/// Returns the source alongside the findings because the reporter needs it to show the offending
/// line, and reading the file a second time to get it would be both slower and a chance for the
/// two reads to disagree.
///
/// # Errors
///
/// Fails if the file cannot be read as UTF-8.
#[cfg(test)]
#[expect(clippy::or_fun_call, reason = "constructing a borrowed current-directory path is allocation-free")]
pub(crate) fn check_file(
    checker: &WordChecker,
    config: &Config,
    path: &Utf8Path,
    vocabulary: Option<&Vocabulary>,
) -> Result<(String, Vec<Finding>), String> {
    let source = read_source(path)?;
    let language = language_for(config, path).unwrap_or(Language::PlainText);
    let ignores = patterns::Ignores::compile(&config.skip_patterns).map_err(|error| error.to_string())?;
    let mut scratch = WorkerScratch::default();

    let mut findings = Vec::new();
    SourceChecker {
        checker,
        config,
        resolved: None,
        vocabulary,
        ignores: &ignores,
        fuse_observations: false,
    }
    .check(Some(path), language, &source, &mut scratch, &mut findings)?;
    let root = ProjectRoot::new(path.parent().unwrap_or(Utf8Path::new("."))).map_err(project_root_error)?;
    check_links(config, language, &root, path, &source, &mut findings);
    arbitrate(&mut findings, 0);

    Ok((source, findings))
}

pub(crate) fn check_file_resolved(
    resolved: &Resolved,
    path: &Utf8Path,
    vocabulary: Option<&Vocabulary>,
) -> Result<(String, Vec<Finding>), String> {
    check_resolved_file_with(resolved, path, vocabulary, &mut WorkerScratch::default(), None)
}

fn check_resolved_file_with(
    resolved: &Resolved,
    path: &Utf8Path,
    vocabulary: Option<&Vocabulary>,
    scratch: &mut WorkerScratch,
    cache: Option<CacheContext<'_>>,
) -> Result<(String, Vec<Finding>), String> {
    let mut key_for = CacheKey::current;
    check_resolved_file_with_key(
        resolved,
        path,
        // #[gamma::skip(expr.decrement, expr.increment, tag = "native-boundary", reason = "read_source_within rejects anything over MAX_FILE_BYTES before it compares the reservation, so one byte more or less differs only for a file of exactly 256 MiB or one that grows while it is read, which no portable test creates.")]
        MAX_FILE_BYTES,
        vocabulary,
        scratch,
        cache,
        &mut key_for,
        false,
        None,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "a parallel run passes each file's memory reservation alongside its context"
)]
fn check_resolved_file_with_fused(
    resolved: &Resolved,
    path: &Utf8Path,
    reserved: u64,
    vocabulary: Option<&Vocabulary>,
    scratch: &mut WorkerScratch,
    cache: Option<CacheContext<'_>>,
    fuse_observations: bool,
    name: Option<&mut NameFindings>,
) -> Result<(String, Vec<Finding>), String> {
    let mut key_for = CacheKey::current;
    check_resolved_file_with_key(
        resolved,
        path,
        reserved,
        vocabulary,
        scratch,
        cache,
        &mut key_for,
        fuse_observations,
        name,
    )
}

#[expect(clippy::too_many_arguments, reason = "the test seams inject the cache key and the name output")]
fn check_resolved_file_with_key(
    resolved: &Resolved,
    path: &Utf8Path,
    reserved: u64,
    vocabulary: Option<&Vocabulary>,
    scratch: &mut WorkerScratch,
    cache: Option<CacheContext<'_>>,
    key_for: &mut CacheKeyFn<'_>,
    fuse_observations: bool,
    mut name: Option<&mut NameFindings>,
) -> Result<(String, Vec<Finding>), String> {
    let checks_name = resolved.config.checks(SegmentKind::FileName);
    let mut name_only = |scratch: &mut WorkerScratch| {
        if let Some(name) = &mut name {
            // #[gamma::skip(cond.always_true, tag = "equivalent", reason = "checks_name is config.checks(FileName), and check_name returns None itself when the configuration does not check file names, so checking regardless assigns the same None.")]
            **name = if checks_name {
                resolved
                    .checker()
                    .ok()
                    .and_then(|checker| check_name(checker, &resolved.config, path, scratch))
            } else {
                None
            };
        }
    };

    let source = match read_source_within(path, reserved) {
        Ok(source) => source,
        Err(error) => {
            name_only(scratch);
            return Err(error);
        }
    };
    let language = resolved.language_for(path).unwrap_or(Language::PlainText);
    let ignores = match resolved.ignores() {
        Ok(ignores) => ignores,
        Err(error) => {
            name_only(scratch);
            return Err(error.to_string());
        }
    };

    let cache_key = cache.and_then(|context| {
        match CacheKey::new(context.root, resolved, path, &source, language, vocabulary)
            .and_then(|base| key_for(&base, Some(context.cache.link_states())).map(|key| (base, key)))
        {
            Ok((base, key)) => Some((context, base, key)),
            Err(error) => {
                scratch.cache_warnings.push(format!(
                    "could not fingerprint cache inputs for {path}; checked it normally: {error}"
                ));
                None
            }
        }
    });

    if let Some((context, _base, key)) = &cache_key {
        match context.cache.get(key) {
            Ok(Lookup::Hit(mut findings)) => {
                let names = take_name_findings(path, &mut findings);
                if let Some(name) = name {
                    *name = names;
                }
                return Ok((source, findings));
            }
            Ok(Lookup::Miss) => {}
            Ok(Lookup::Healed { message }) => scratch.cache_warnings.push(message),
            Err(error) => scratch.cache_warnings.push(format!(
                "could not read findings cache entry for {path}; checked it normally: {error}"
            )),
        }
    }

    let word_checker = resolved.checker().map_err(|error| error.to_string())?;
    // Names are stored with the contents, so that a cache hit answers both without a checker.
    // #[gamma::skip(logical.and_remove_left, tag = "equivalent", reason = "checks_name is config.checks(FileName), and check_name returns None itself when the configuration does not check file names, so dropping that operand computes the same None.")]
    // #[gamma::skip(cond.always_true, logical.and_remove_right, logical.and_to_or, tag = "performance-only", reason = "These only add calls where check_name returns None because names are not checked, or where its result is discarded because there is neither a name output nor a cache entry to store it in, so only the time spent differs.")]
    let names = if checks_name && (name.is_some() || cache_key.is_some()) {
        check_name(word_checker, &resolved.config, path, scratch)
    } else {
        None
    };
    let checked = check_uncached(
        resolved,
        word_checker,
        path,
        language,
        &source,
        ignores,
        vocabulary,
        fuse_observations,
        scratch,
    );

    if let (Ok(findings), Some((context, base, key))) = (&checked, cache_key)
        && cache_key_matches(key_for(&base, None), &key, path, &mut scratch.cache_warnings)
        && let Err(error) = context
            .cache
            .put(&key, findings.iter().chain(names.iter().flat_map(|(_name, names)| names)))
    {
        scratch
            .cache_warnings
            .push(format!("could not write findings cache entry for {path}: {error}"));
    }

    if let Some(name) = name {
        *name = names;
    }

    checked.map(|findings| (source, findings))
}

type NameFindings = Option<(String, Vec<Finding>)>;

/// Removes the findings in a file's name from the findings a cache entry stored for the file.
fn take_name_findings(path: &Utf8Path, findings: &mut Vec<Finding>) -> NameFindings {
    let names: Vec<Finding> = findings
        .extract_if(.., |finding| finding.segment_kind() == Some(SegmentKind::FileName))
        .collect();
    if names.is_empty() {
        return None;
    }

    Some((path.file_name()?.to_owned(), names))
}

#[expect(clippy::too_many_arguments, reason = "one file's check needs every part of its resolved context")]
#[expect(clippy::or_fun_call, reason = "constructing a borrowed current-directory path is allocation-free")]
fn check_uncached(
    resolved: &Resolved,
    checker: &WordChecker,
    path: &Utf8Path,
    language: Language,
    source: &str,
    ignores: &patterns::Ignores,
    vocabulary: Option<&Vocabulary>,
    fuse_observations: bool,
    scratch: &mut WorkerScratch,
) -> Result<Vec<Finding>, String> {
    let mut findings = Vec::new();

    SourceChecker {
        checker,
        config: &resolved.config,
        resolved: Some(resolved),
        ignores,
        vocabulary,
        fuse_observations,
    }
    .check(Some(path), language, source, scratch, &mut findings)?;
    let fallback;
    let root = if let Some(root) = resolved.project_root() {
        root
    } else {
        fallback =
        // #[gamma::skip(try.propagate_to_unwrap, tag = "native-boundary", reason = "The fallback ProjectRoot is constructed only after opening, reading and successfully checking a real file without a bound resolved project root. Its parent already resolved successfully during that read; an Err here requires an intervening native filesystem resolution/permission failure.")]
        ProjectRoot::new(path.parent().unwrap_or(Utf8Path::new(
        // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, tag = "equivalent", reason = "Utf8Path::parent returns Some even for a bare filename (the empty path). Paths with parent=None are roots or empty paths, neither of which read_source can read as a UTF-8 regular source file before reaching this fallback. The unwrap_or('.') argument is therefore never selected in successful file checking.")]
        "."))).map_err(project_root_error)?;
        &fallback
    };
    check_links(&resolved.config, language, root, path, source, &mut findings);
    arbitrate(&mut findings, 0);

    Ok(findings)
}

/// Whether the inputs of a finished check, `revalidated` afresh, are still the ones its result is
/// keyed by.
///
/// A document's key takes each link target in the state the run first saw it in, so a hit answers
/// for the tree as the run found it. Storing is stricter: a result computed while a target was being
/// edited is not stored under the key of the target's earlier state.
fn cache_key_matches(revalidated: io::Result<String>, expected: &str, path: &Utf8Path, warnings: &mut Vec<String>) -> bool {
    match revalidated {
        Ok(actual) => actual == expected,
        Err(error) => {
            warnings.push(format!(
                "could not revalidate cache inputs after checking {path}; the result was not cached: {error}"
            ));
            false
        }
    }
}

pub(crate) fn read_source(path: &Utf8Path) -> Result<String, String> {
    // #[gamma::skip(expr.decrement, expr.increment, tag = "native-boundary", reason = "read_source_within rejects anything over MAX_FILE_BYTES before it compares the reservation, so one byte more or less differs only for a file of exactly 256 MiB or one that grows while it is read, which no portable test creates.")]
    read_source_within(path, MAX_FILE_BYTES)
}

/// Reads `path` as text, holding no more than the `reserved` bytes a parallel run set aside for it.
///
/// A file that grew after the run measured it is a failure rather than a read past the reservation,
/// because the run's memory bound is the sum of its reservations.
fn read_source_within(path: &Utf8Path, reserved: u64) -> Result<String, String> {
    let mut file = File::open(path).map_err(io_error_string)?;
    // #[gamma::skip(try.propagate_to_unwrap, tag = "native-boundary", reason = "Reading metadata of a file that File::open has just opened fails only on a native filesystem or handle error, which no portable test can arrange.")]
    let size = file.metadata().map_err(io_error_string)?.len();
    // #[gamma::skip(cond.always_false, tag = "outofmem", reason = "Without the guard an oversized file is read whole and its size reserved up front, so the over-limit case allocates beyond the test memory budget.")]
    if
    // #[gamma::skip(relational.gt_to_ge, tag = "native-boundary", reason = "The comparison differs only for a file of exactly MAX_FILE_BYTES (256 MiB), which no portable test creates.")]
    size > MAX_FILE_BYTES {
        return Err(format!("file is {size} bytes, exceeding the {MAX_FILE_BYTES}-byte checking limit"));
    }
    // #[gamma::skip(cond.always_false, tag = "performance-only", reason = "Without this early return the bounded read below runs with the same reservation as its limit and fails with the same grew(reserved) message, after reading up to one byte past the reservation.")]
    if size > reserved {
        return Err(grew(reserved));
    }

    // #[gamma::skip(expr.increment, tag = "native-boundary", reason = "size is at most reserved here, so a limit one byte higher differs only when the file grows between the metadata call and the read, a race no portable test can arrange.")]
    read_source_with(&mut file, size, reserved)
}

fn grew(limit: u64) -> String {
    format!("file grew beyond {limit} bytes while it was being checked; check it again once nothing is writing to it")
}

// #[gamma::skip(parameter.default_shadow, tag = "performance-only", reason = "size only seeds the Vec::with_capacity reservation; read_to_end grows the buffer as needed, so the bytes read, the limit check, UTF-8 validation and the returned text do not depend on it.")]
fn read_source_with(reader: &mut dyn io::Read, size: u64, limit: u64) -> Result<String, String> {
    let mut bytes = Vec::with_capacity(
        usize::try_from(
            // #[gamma::skip(expr.increment, tag = "performance-only", reason = "size is used only as Vec::with_capacity's initial reservation. Read length, bounded limit+1 enforcement, UTF-8 validation and returned contents do not depend on that capacity. Only the allocation pattern changes.")]
            size,
        )
        .unwrap_or(
            // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "read_source rejects files above MAX_FILE_BYTES before calling this, so size always fits in usize on the supported 32/64-bit targets and this fallback capacity is never selected.")]
            0,
        ),
    );
    read_source_with_limit(reader, &mut bytes, limit)
}

fn read_source_with_limit(reader: &mut dyn io::Read, bytes: &mut Vec<u8>, limit: u64) -> Result<String, String> {
    let _read = reader.take(limit + 1).read_to_end(bytes).map_err(io_error_string)?;
    if u64::try_from(bytes.len()).unwrap_or(
        // #[gamma::skip(expr.decrement, tag = "native-boundary", reason = "bytes.len() is usize, and u64::try_from always succeeds on the supported 32/64-bit native targets. Replacing only the unreachable unwrap_or(u64::MAX) fallback with MAX-1 cannot change the size comparison.")]
        u64::MAX,
    ) > limit
    {
        return Err(grew(limit));
    }

    String::from_utf8(core::mem::take(bytes)).map_err(|error| error.to_string())
}

/// Adds the broken links of a Markdown file to `findings`, in with the misspellings.
///
/// Kept out of [`check_source`] because it is the one check that needs to know where the file is
/// rather than only what is in it: a relative link means nothing without the document it was
/// written in. That is also why an editor's unsaved buffer does not get this check.
///
/// The links are appended unordered; the caller arbitrates the whole vector afterwards.
fn check_links(config: &Config, language: Language, root: &ProjectRoot, path: &Utf8Path, source: &str, findings: &mut Vec<Finding>) {
    if !config.markdown_links || language != Language::Markdown {
        return;
    }

    let mut broken = Vec::new();
    links::check(root, path, source, &mut broken);
    // #[gamma::skip(cond.always_false, tag = "performance-only", reason = "With no broken links the scan below filters an empty list, so skipping it changes nothing but the work done.")]
    if broken.is_empty() {
        return;
    }

    // The same directives that withdraw a misspelling withdraw a link, because a document that has
    // to show a link it cannot resolve — a manual, a template — needs one way of saying so rather
    // than two.
    let suppressions = Suppressions::scan(source);

    findings.extend(
        broken
            .into_iter()
            .filter(|finding| !suppressions.suppresses(finding.span().start, finding.target()))
            .map(Finding::link),
    );
}

fn io_error_string(error: io::Error) -> String {
    let message = error.to_string();
    drop(error);
    message
}

// Reached only when a native filesystem race fails canonicalization of a just-read file's parent.
#[cfg_attr(coverage_nightly, coverage(off))]
#[expect(clippy::needless_pass_by_value, reason = "Result::map_err passes the owned error")]
// #[gamma::skip(fn_value.xyzzy_string, fn_value.empty_string, tag = "native-boundary", reason = "ProjectRoot::new fails here only when canonicalizing the parent of a file that was just read fails, a native filesystem race no portable test can arrange.")]
fn project_root_error(error: Error) -> String {
    error.to_string()
}

/// Checks every file and reports what it finds.
///
/// A file that cannot be read is reported and the run carries on. A run over a repository will
/// meet a file that is not UTF-8, or that a build tool is writing to at that moment, and
/// abandoning the other nine hundred files over it would make the tool unusable in exactly the
/// setting it is meant for.
///
/// # Errors
///
/// Fails only if the host's output stream does; anything wrong with an individual file is
/// reported rather than returned.
// #[gamma::skip(parameter.default_shadow, tag = "timeout", reason = "A zero job count selects every available thread, oversubscribing the host when many test runs execute in parallel until they exceed the timeout.")]
pub(crate) fn execute(
    host: &mut dyn Host,
    reporter: &mut dyn Reporter,
    profile: &dyn Profile,
    files: &[Utf8PathBuf],
    jobs: usize,
    filters: &Filters<'_>,
) -> io::Result<Summary> {
    let host_directory = host.cache_directory();
    execute_with_cache(
        host,
        reporter,
        profile,
        files,
        // #[gamma::skip(expr.increment, tag = "timeout", reason = "An extra job moves single-job runs onto the parallel path and adds a worker to parallel ones, so tests that rendezvous an exact number of worker threads at a Barrier wait forever.")]
        jobs,
        filters,
        &mut |root| {
            let directory = Utf8PathBuf::from_path_buf(host_directory.clone()?).map_err(|directory| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("the cache directory {} is not UTF-8", directory.display()),
                )
            });
            Some(directory.map(|directory| FindingsCache::open(&directory, root)))
        },
    )
}

// #[gamma::skip(parameter.default_shadow, tag = "timeout", reason = "Shadowing jobs with 0 selects every available thread, so tests that rendezvous an exact number of worker threads at a Barrier wait forever, and parallel test runs oversubscribe the host.")]
fn execute_with_cache(
    host: &mut dyn Host,
    reporter: &mut dyn Reporter,
    profile: &dyn Profile,
    files: &[Utf8PathBuf],
    jobs: usize,
    filters: &Filters<'_>,
    open_cache: &mut dyn FnMut(&Utf8Path) -> Option<io::Result<FindingsCache>>,
) -> io::Result<Summary> {
    let jobs = if
    // #[gamma::skip(cond.always_true, cond.negate, relational.eq_to_ne, tag = "timeout", reason = "Selecting available_threads() for an explicit job count ignores the requested worker count, so tests that rendezvous an exact number of worker threads at a Barrier wait forever.")]
    jobs == 0 {
        available_threads()
    } else {
        // #[gamma::skip(iter.min_to_max, tag = "timeout", reason = "max(MAX_JOBS) raises every explicit job count to at least 64, so runs spawn up to one worker per file and tests that rendezvous an exact number of workers at a Barrier wait forever.")]
        jobs.min(
            // #[gamma::skip(expr.decrement, expr.increment, tag = "timeout", reason = "The cap test rendezvouses exactly MAX_JOBS workers at a Barrier; a cap one lower or one higher leaves a worker waiting there forever.")]
            MAX_JOBS,
        )
    };
    let mut summary = Summary::default();
    let cache = match profile.cache_root().and_then(open_cache) {
        Some(Ok(cache)) => Some(cache),
        Some(Err(error)) => {
            writeln!(
                host.err(),
                "spellotron: persistent findings cache is unavailable; checking normally: {error}"
            )?;
            None
        }
        None => None,
    };
    let cache_context = profile
        .cache_root()
        .zip(cache.as_ref())
        .map(|(root, cache)| CacheContext { root, cache });
    let check_context = FileCheckContext {
        profile,
        vocabulary: filters.vocabulary,
        cache: cache_context,
        tally_words: filters.fuse_variants,
    };

    if filters.fuse_variants {
        execute_fused_variants(host, reporter, profile, files, jobs, filters, check_context, &mut summary)?;
    } else if (
        // #[gamma::skip(relational.lt_to_gt, tag = "timeout", reason = "files.len() > 2 sends every run of three or more files down the sequential path, so tests that rendezvous several worker threads at a Barrier wait forever.")]
        files.len() < 2
    ) || jobs < 2
    {
        let mut scratch = WorkerScratch::default();

        for path in files {
            // #[gamma::skip(expr.decrement, expr.increment, tag = "native-boundary", reason = "read_source_within rejects anything over MAX_FILE_BYTES before it compares the reservation, so one byte more or less differs only for a file of exactly 256 MiB or one that grows while it is read, which no portable test creates.")]
            let checked = check_one(check_context, path, MAX_FILE_BYTES, &mut scratch);
            report_checked(host, reporter, filters, &mut summary, path, checked)?;
        }
    } else {
        check_parallel(host, reporter, files, jobs, filters, check_context, &mut summary)?;
    }

    if let Some(cache) = &cache
        && let Err(error) = cache.finish()
    {
        writeln!(host.err(), "spellotron: could not update the findings cache: {error}")?;
    }

    reporter.finish(host, summary)?;

    Ok(summary)
}

/// Checks every file with inline word tallying and observation capture, builds a vocabulary from
/// the accumulated counts, resolves variant findings from the captured observations, and reports
/// everything in path order.
///
/// This is the fused pipeline: instead of a separate pre-pass that reads, extracts, tokenizes,
/// and profiles every file just to count words, the checking pass does both jobs at once via the
/// observation callback. The trade-off is that all results must be buffered until the global word
/// counts are complete, because a variant finding for any one file depends on the tallies from
/// every other file.
///
/// Memory is bounded by capping the buffered results at `batch_size(jobs)` × 2 files and
/// [`MAX_RETAINED_BYTES`] of source, falling back to the non-fused separate pre-pass when the
/// selection exceeds either.
#[expect(
    clippy::too_many_arguments,
    reason = "the parallel entry point needs the same context any other execute path does"
)]
fn execute_fused_variants(
    host: &mut dyn Host,
    reporter: &mut dyn Reporter,
    profile: &dyn Profile,
    files: &[Utf8PathBuf],
    jobs: usize,
    filters: &Filters<'_>,
    context: FileCheckContext<'_>,
    summary: &mut Summary,
) -> io::Result<()> {
    let Some(reserved) = fused_reservations(files.len(), jobs, &|index| source_size(&files[index])) else {
        return execute_fused_fallback(host, reporter, profile, files, jobs, filters, summary);
    };

    let mut buffered: Vec<(usize, Checked)> = Vec::with_capacity(files.len());

    if files.len() < 2 || jobs < 2 {
        let mut scratch = WorkerScratch::default();
        for (index, path) in files.iter().enumerate() {
            let checked = check_one(context, path, reserved[index], &mut scratch);
            buffered.push((index, checked));
        }
    } else {
        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "fused_check_parallel fails only when a task cannot be sent, and its task receiver stays alive until it returns, so it always returns Ok.")]
        fused_check_parallel(
            files,
            &reserved,
            // #[gamma::skip(expr.increment, tag = "performance-only", reason = "One more job only enlarges both channels and adds a worker; the same files are checked and the results are sorted into path order before reporting.")]
            // #[gamma::skip(expr.decrement, tag = "timeout", reason = "One job fewer shrinks both channels by sixteen slots each while up to 2*batch_size(jobs) files are admitted, and the caller sends every task before receiving any result, so a run near that budget blocks forever with both channels full.")]
            jobs,
            context,
            &mut buffered,
        )?;
    }

    // Merge per-file word counts and compute variants.
    let tallies = buffered.iter_mut().filter_map(|(_index, checked)| checked.word_counts.take());
    let counts = merge_tallies(tallies);
    let vocabulary = Vocabulary::from_counts(counts);

    // #[gamma::skip(option.some_to_none, literal.bool_flip, tag = "equivalent", reason = "report_checked reads only the baseline and diff of its filters; the vocabulary and fuse flag are consumed before reporting.")]
    let fused_filters = Filters {
        baseline: filters.baseline,
        diff: filters.diff,
        vocabulary: Some(&vocabulary),
        fuse_variants: false,
    };

    // Resolve variant observations and report in path order.
    buffered.sort_by_key(|(index, _)| *index);
    for (index, mut checked) in buffered {
        let path = &files[index];

        if let (Ok((source, findings)), Some(observed)) = (&mut checked.contents, &checked.observed) {
            resolve_variant_observations(&observed.resolved, source, &vocabulary, &observed.words, findings);
        }

        report_checked(host, reporter, &fused_filters, summary, path, checked)?;
    }

    Ok(())
}

/// Fallback when the selection exceeds the fused pipeline's memory budget: counts the words every
/// check observes in a first pass, then streams checking results without buffering.
///
/// The variant table is built whatever the first file's settings say, because each file's own
/// settings decide whether its check reports variants.
fn execute_fused_fallback(
    host: &mut dyn Host,
    reporter: &mut dyn Reporter,
    profile: &dyn Profile,
    files: &[Utf8PathBuf],
    jobs: usize,
    filters: &Filters<'_>,
    summary: &mut Summary,
) -> io::Result<()> {
    let vocabulary = Vocabulary::from_counts(tally(profile, files, jobs));

    // #[gamma::skip(option.some_to_none, literal.bool_flip, tag = "equivalent", reason = "report_checked reads only the baseline and diff of its filters; the vocabulary reaches the checks through streaming_context instead.")]
    let streaming_filters = Filters {
        baseline: filters.baseline,
        diff: filters.diff,
        vocabulary: Some(&vocabulary),
        fuse_variants: false,
    };

    let streaming_context = FileCheckContext {
        profile,
        vocabulary: Some(&vocabulary),
        cache: None,
        tally_words:
        // #[gamma::skip(literal.bool_flip, tag = "performance-only", reason = "Tallying only adds word counts and observations to each result, which report_checked ignores; the cache it would bypass is already None here, so the findings are the same.")]
        false,
    };

    if files.len() < 2 || jobs < 2 {
        let mut scratch = WorkerScratch::default();
        for path in files {
            // #[gamma::skip(expr.decrement, expr.increment, tag = "native-boundary", reason = "read_source_within rejects anything over MAX_FILE_BYTES before it compares the reservation, so one byte more or less differs only for a file of exactly 256 MiB or one that grows while it is read, which no portable test creates.")]
            let checked = check_one(streaming_context, path, MAX_FILE_BYTES, &mut scratch);
            report_checked(host, reporter, &streaming_filters, summary, path, checked)?;
        }
    } else {
        check_parallel(
            host,
            reporter,
            files,
            // #[gamma::skip(expr.decrement, expr.increment, tag = "performance-only", reason = "This branch has at least two jobs, so one more or one fewer still leaves at least one worker; check_parallel reports the same files in path order with any worker count.")]
            jobs,
            &streaming_filters,
            streaming_context,
            summary,
        )?;
    }

    Ok(())
}

/// Resolves captured word observations into variant findings and re-arbitrates the full finding
/// list so that spelling, link, and variant findings undergo one precedence pass with correct
/// span ordering.
///
/// No file is re-read, re-extracted, re-tokenized, or re-checked: the observations were captured
/// from the checker callback during the single checking pass.
fn resolve_variant_observations(
    resolved: &Resolved,
    source: &str,
    vocabulary: &Vocabulary,
    observations: &[WordObservation],
    findings: &mut Vec<Finding>,
) {
    if !resolved.config.report_english_variants {
        return;
    }

    let variants = vocabulary.variants();
    // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "With no variants no observation has a preferred form, so the loop adds nothing and the final arbitration leaves the already arbitrated findings unchanged.")]
    if variants.is_empty() {
        return;
    }

    let Ok(ignores) = resolved.ignores() else {
        return;
    };
    let Ok(checker) = resolved.checker() else {
        return;
    };
    let mut ignored_ranges = None;
    let before = findings.len();

    for observation in observations {
        let word = source
            .get(observation.span.start..observation.span.end)
            .expect("observations record spans of tokens cut from this same source");

        if let Some(finding) = variant_finding(checker, Some(variants), word, observation.span, |span| {
            covered(ignored_ranges.get_or_insert_with(|| ignores.matches(source)), span)
        }) {
            findings.push(Finding::variant(observation.kind, finding));
        }
    }

    // Spelling, link, and variant findings are arbitrated together so the precedence and span
    // order match a check that reported variants inline.
    if
    // #[gamma::skip(cond.always_true, relational.gt_to_ge, tag = "equivalent", reason = "The file check arbitrated these findings before they were buffered, and arbitrating an arbitrated vector with nothing added leaves it unchanged.")]
    findings.len() > before {
        arbitrate_into(findings, before);
    }
}

/// The parallel portion of the fused variant pipeline: checks files on worker threads,
/// collecting all results into the caller's buffer.
fn fused_check_parallel(
    files: &[Utf8PathBuf],
    reserved: &[u64],
    jobs: usize,
    context: FileCheckContext<'_>,
    buffered: &mut Vec<(usize, Checked)>,
) -> io::Result<()> {
    thread::scope(|scope| {
        let capacity =
        // #[gamma::skip(call.replace_with_default, call_result.default, tag = "timeout", reason = "A zero capacity turns both channels into rendezvous channels; the caller sends every task before receiving any result, so it blocks forever once each worker holds an unreported result.")]
        batch_size(
        // #[gamma::skip(expr.increment, tag = "performance-only", reason = "batch_size(jobs + 1) only enlarges both channels, which cannot block the caller or change the worker count, task indices, checks or result ordering.")]
        // #[gamma::skip(expr.decrement, tag = "timeout", reason = "batch_size(jobs - 1) shrinks both channels by 16 slots each while the caller still admits up to 2*batch_size(jobs) files and sends every task before receiving any result, so a run near that budget blocks forever with both channels full.")]
        jobs);
        let (tasks_tx, tasks_rx) = bounded::<(usize, u64)>(
            // #[gamma::skip(expr.decrement, expr.increment, tag = "performance-only", reason = "These change only fused task/result channel capacity, not the worker count, task indices, checks or result ordering. The caller admits at most 2*batch_size(jobs) files, and parallel dispatch has >=2 workers: a single +/-1 queue adjustment retains producer/worker slack and completion.")]
            capacity,
        );
        let (results_tx, results_rx) = bounded::<(usize, Checked)>(
            // #[gamma::skip(expr.decrement, expr.increment, tag = "performance-only", reason = "These change only fused task/result channel capacity, not the worker count, task indices, checks or result ordering. The caller admits at most 2*batch_size(jobs) files, and parallel dispatch has >=2 workers: a single +/-1 queue adjustment retains producer/worker slack and completion.")]
            capacity,
        );
        (
            // #[gamma::skip(literal.int_increment, range.exclusive_to_inclusive, iter.min_to_max, expr.decrement, expr.increment, tag = "performance-only", reason = "These change only how many workers share the task queue, which stays at least one. The queues hold 2*batch_size(jobs) entries, at least the 2*batch_size(jobs) files the caller admits, so even one worker cannot leave the caller blocked, and results are buffered and sorted by index before reporting.")]
            0..jobs.min(
                // #[gamma::skip(expr.increment, tag = "performance-only", reason = "One more than files.len() only matters when there are fewer files than jobs, adding a worker that receives no task and exits when the queue closes.")]
                files.len(),
            )
        )
            .for_each(|_worker| {
                let tasks = tasks_rx.clone();
                let results = results_tx.clone();
                let _worker = scope.spawn(move || check_worker(context, files, &tasks, &results));
            });

        drop(results_tx);

        (|| {
            // Send all tasks.
            // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "tasks_rx stays alive in this scope, so send never reports a disconnection.")]
            for (index, &reserved) in reserved.iter().enumerate() {
                tasks_tx.send((index, reserved)).map_err(|_disconnected| {
                    io::Error::other(
                        // #[gamma::skip(literal.str_to_xyzzy, literal.str_to_empty, tag = "equivalent", reason = "tasks_rx stays alive in this scope, so send never reports a disconnection and this message is never built.")]
                        "all checking workers stopped before the run completed",
                    )
                })?;
            }
            drop(tasks_tx);

            // Collect all results.
            while let Ok(result) = results_rx.recv() {
                buffered.push(result);
            }

            Ok(())
        })()
    })
}

fn report_checked(
    host: &mut dyn Host,
    reporter: &mut dyn Reporter,
    filters: &Filters<'_>,
    summary: &mut Summary,
    path: &Utf8Path,
    checked: Checked,
) -> io::Result<()> {
    for warning in checked.warnings {
        writeln!(host.err(), "spellotron: {}", sanitize::present(&warning, false))?;
    }

    let mut findings_count = 0;

    if let Some((source, mut findings)) = checked.name {
        let line_index = LineIndex::new(&source);
        filters.withdraw(path, &source, &mut findings, &line_index);
        findings_count += findings.len();
        reporter.file(
            host,
            &FileFindings {
                path,
                source: &source,
                findings: &findings,
                line_index,
            },
        )?;
    }

    let failed = match checked.contents {
        Ok((source, mut findings)) => {
            let line_index = LineIndex::new(&source);
            filters.withdraw(path, &source, &mut findings, &line_index);
            findings_count += findings.len();

            reporter.file(
                host,
                &FileFindings {
                    path,
                    source: &source,
                    findings: &findings,
                    line_index,
                },
            )?;
            false
        }
        Err(message) => {
            reporter.failure(host, path, &message)?;
            true
        }
    };

    summary.record_file(findings_count, failed);

    Ok(())
}

/// Streams results from a persistent bounded worker set, reporting each file as soon as every
/// earlier file has been reported.
///
/// Workers receive file indices through a bounded channel and return results through another.
/// The main thread drains consecutive results in path order and refills the task channel with
/// `try_send`, keeping workers busy without a batch barrier. Outstanding (sent-but-not-reported)
/// tasks are capped at the channel capacity and at [`MAX_RETAINED_BYTES`] of source, since each
/// result holds its file's text until it is reported.
fn check_parallel(
    host: &mut dyn Host,
    reporter: &mut dyn Reporter,
    files: &[Utf8PathBuf],
    jobs: usize,
    filters: &Filters<'_>,
    context: FileCheckContext<'_>,
    summary: &mut Summary,
) -> io::Result<()> {
    thread::scope(|scope| {
        let capacity =
        // #[gamma::skip(call.replace_with_default, call_result.default, tag = "timeout", reason = "A zero capacity turns the task channel into a rendezvous channel and gives fill_pipeline no budget, so no task is ever queued and the caller waits forever for a result.")]
        batch_size(
        // #[gamma::skip(expr.decrement, expr.increment, tag = "performance-only", reason = "These change only the pipeline's queue and refill budget; the initial fill and every refill share the same capacity, workers still process every index, and results are reported in path order, so only buffering and throughput differ.")]
        jobs);
        let (tasks_tx, tasks_rx) = bounded::<(usize, u64)>(
            // #[gamma::skip(expr.decrement, expr.increment, tag = "performance-only", reason = "These change only the pipeline's queue and refill budget; the initial fill and every refill share the same capacity, workers still process every index, and results are reported in path order, so only buffering and throughput differ.")]
            capacity,
        );
        let (results_tx, results_rx) = bounded::<(usize, Checked)>(
            // #[gamma::skip(expr.decrement, expr.increment, tag = "performance-only", reason = "The caller never sends results and receives them one at a time, so the result channel's capacity only changes how far workers run ahead of reporting.")]
            capacity,
        );
        (
            // #[gamma::skip(literal.int_increment, range.exclusive_to_inclusive, expr.decrement, expr.increment, iter.min_to_max, tag = "timeout", reason = "Each of these spawns a worker count other than min(files, jobs), so the tests that rendezvous exactly that many workers at a Barrier wait forever.")]
            0..files.len().min(jobs)
        )
            .for_each(|_worker| {
                let tasks = tasks_rx.clone();
                let results = results_tx.clone();

                let _worker = scope.spawn(move || check_worker(context, files, &tasks, &results));
            });

        drop(results_tx);

        let checked = (|| {
            let mut next_to_send =
            // #[gamma::skip(literal.int_increment, tag = "timeout", reason = "Starting at index 1 never sends file 0, so the caller waits forever for the result it must report first.")]
            0usize;
            let mut next_to_report = 0usize;
            let mut pending: BTreeMap<usize, Checked> = BTreeMap::new();
            let size_of = |index: usize| source_size(&files[index]);
            // #[gamma::skip(expr.increment, tag = "equivalent", reason = "Retained only indexes sizes for files below the file count, so one extra slot stays zero and is never read.")]
            let mut retained = Retained::new(files.len(), &size_of);

            // Fill the pipeline up to the channel's capacity.
            // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "tasks_rx stays alive in this scope, so try_send never reports a disconnection and fill_pipeline cannot fail here.")]
            fill_pipeline(
                &tasks_tx,
                // #[gamma::skip(expr.decrement, tag = "equivalent", reason = "The later refills use the true file count, so sending one task fewer here is made up after the first result.")]
                files.len(),
                &mut next_to_send,
                next_to_report,
                // #[gamma::skip(expr.decrement, expr.increment, tag = "performance-only", reason = "The budget only bounds how many tasks are in flight; the refill after each result keeps the queue fed either way, and results are reported in path order.")]
                capacity,
                &mut retained,
            )?;

            // #[gamma::skip(relational.lt_to_le, tag = "timeout", reason = "Waiting for a result after the last file has been reported blocks forever on the result channel, which the idle workers keep open.")]
            while next_to_report < files.len() {
                // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "Every worker holds a result sender until the task channel closes after this loop, and a panicking worker aborts the process, so receiving here never sees a disconnection.")]
                let (index, checked) = receive_result(&results_rx)?;
                // #[gamma::skip(expr.increment, tag = "timeout", reason = "Filing each result one index late leaves file 0 missing from pending, so nothing is ever reported and the caller waits forever.")]
                let _previous = pending.insert(index, checked);

                // Drain every consecutive result starting from the next expected index.
                while let Some(checked) = pending.remove(&next_to_report) {
                    report_checked(host, reporter, filters, summary, &files[next_to_report], checked)?;
                    // #[gamma::skip(stmt.delete_call, tag = "timeout", reason = "Without releasing a reported file its bytes stay held, so once the retained budget is full no further file is admitted and the caller waits forever for its result.")]
                    retained.release(next_to_report);
                    // #[gamma::skip(stmt.delete_assign, literal.int_decrement, tag = "timeout", reason = "Without advancing next_to_report the outer loop never reaches the file count and waits forever for a result that has already been reported.")]
                    next_to_report += 1;
                }

                // Refill the pipeline with newly available budget.
                // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "tasks_rx stays alive in this scope, so try_send never reports a disconnection and fill_pipeline cannot fail here.")]
                fill_pipeline(
                    &tasks_tx,
                    // #[gamma::skip(expr.decrement, tag = "timeout", reason = "One less than the file count never sends the last file, so the caller waits forever for its result.")]
                    files.len(),
                    &mut next_to_send,
                    next_to_report,
                    // #[gamma::skip(expr.decrement, expr.increment, tag = "performance-only", reason = "The budget only bounds how many tasks are in flight; the refill after each result keeps the queue fed either way, and results are reported in path order.")]
                    capacity,
                    &mut retained,
                )?;
            }

            Ok(())
        })();

        drop(tasks_tx);

        checked
    })
}

/// Sends tasks while the outstanding count stays below `budget`, their source fits in `retained`,
/// and the channel has room.
// #[gamma::skip(parameter.default_shadow, fn_value.ok, tag = "timeout", reason = "Zeroing the file count, cursor, or budget, or sending nothing, leaves files unsent, so the caller waits forever for their results.")]
fn fill_pipeline(
    tasks: &Sender<(usize, u64)>,
    file_count: usize,
    next_to_send: &mut usize,
    next_to_report: usize,
    budget: usize,
    retained: &mut Retained<'_>,
) -> io::Result<()> {
    // #[gamma::skip(cond.negate, relational.lt_to_gt, arith.sub_to_add, tag = "timeout", reason = "Each of these stops sending before every file is queued, so the caller waits forever for the missing results.")]
    // #[gamma::skip(logical.and_remove_right, tag = "equivalent", reason = "Ignoring the budget only queues tasks beyond it, which the bounded channel holds or rejects as full.")]
    while *next_to_send < file_count && *next_to_send - next_to_report < budget {
        // #[gamma::skip(cond.always_true, unary.remove_not, loop.break_to_continue, tag = "timeout", reason = "Refusing every file that fits sends nothing, and retrying one that does not fit spins forever, so the caller never receives the results it waits for.")]
        if !retained.hold(*next_to_send) {
            break;
        }
        match tasks.try_send((*next_to_send, retained.reserved(*next_to_send))) {
            Ok(()) => {
                *next_to_send +=
                // #[gamma::skip(literal.int_increment, tag = "timeout", reason = "Advancing by two skips every other file, so the caller waits forever for the skipped results.")]
                1;
            }
            Err(TrySendError::Full(_)) => {
                retained.release(*next_to_send);
                // #[gamma::skip(loop.break_to_continue, loop.delete_break, tag = "equivalent", reason = "Retrying a full queue spins until a worker takes a task, which every live worker eventually does, so the same tasks are sent.")]
                break;
            }
            Err(TrySendError::Disconnected(_)) => {
                // #[gamma::skip(result.err_to_ok, literal.str_to_empty, literal.str_to_xyzzy, tag = "equivalent", reason = "Both callers keep the task receiver alive while they fill the pipeline, so try_send never reports a disconnection.")]
                return Err(io::Error::other("all checking workers stopped before the run completed"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
fn send_task(tasks: &Sender<(usize, u64)>, index: usize) -> io::Result<()> {
    tasks
        .send((index, MAX_FILE_BYTES))
        .map_err(|_disconnected| io::Error::other("all checking workers stopped before the run completed"))
}

fn receive_result(results: &Receiver<(usize, Checked)>) -> io::Result<(usize, Checked)> {
    results
        .recv()
        .map_err(|_disconnected| io::Error::other("all checking workers stopped before returning their results"))
}

/// Ends the process when a checking worker panics.
///
/// The coordinator waits for every file's result in order, and the other workers keep the result
/// channel open while they wait for more tasks, so a worker that unwound would leave the run
/// waiting forever for a result that never comes.
struct AbortOnPanic;

impl Drop for AbortOnPanic {
    // #[gamma::skip(fn_value.unit, tag = "native-boundary", reason = "Only a panicking worker reaches the abort, and observing it would abort the test process itself.")]
    fn drop(&mut self) {
        // #[gamma::skip(cond.always_false, tag = "native-boundary", reason = "Only a panicking worker reaches the abort, and observing it would abort the test process itself.")]
        if thread::panicking() {
            // #[gamma::skip(stmt.delete_call, tag = "native-boundary", reason = "Only a panicking worker reaches the abort, and observing it would abort the test process itself.")]
            process::abort();
        }
    }
}

fn check_worker(context: FileCheckContext<'_>, files: &[Utf8PathBuf], tasks: &Receiver<(usize, u64)>, results: &Sender<(usize, Checked)>) {
    let _abort = AbortOnPanic;
    let mut scratch = WorkerScratch::default();

    while let Ok((index, reserved)) = tasks.recv() {
        let path = &files[index];
        let checked = check_one(context, path, reserved, &mut scratch);

        if
        // #[gamma::skip(cond.always_false, cond.negate, result.is_err_to_is_ok, tag = "timeout", reason = "A worker that ignores a closed result channel, or stops after a successful send, leaves the collector or task queue waiting forever.")]
        results.send((index, checked)).is_err() {
            break;
        }
    }
}

/// Whether any of `files` reports English variants.
///
/// A variant finding in one file depends on the words of every selected file, so the whole selection
/// is counted when any file asks for the check, including one an override turns it on for while the
/// project's settings leave it off. A file whose settings cannot be resolved asks for nothing; its
/// check reports the failure.
pub(crate) fn reports_variants(profile: &dyn Profile, files: &[Utf8PathBuf]) -> bool {
    files
        .iter()
        .any(|path| profile.for_path(path).is_ok_and(|resolved| resolved.config.report_english_variants))
}

/// Counts the words the checks of `files` observe, on up to `jobs` threads.
///
/// The counts come from the same checker callback the fused pipeline tallies from, so a vocabulary
/// built here agrees with one built inline whatever the tree size or worker count. A file that
/// cannot be resolved, read, or checked contributes nothing, as it does when fused.
///
/// Files are admitted against the same [`MAX_RETAINED_BYTES`] budget as the reporting pass, so
/// counting never holds more source at once than reporting does.
pub(crate) fn tally(profile: &dyn Profile, files: &[Utf8PathBuf], jobs: usize) -> WordCounts {
    tally_admitting(profile, files, jobs, &|index| source_size(&files[index]))
}

fn tally_admitting(profile: &dyn Profile, files: &[Utf8PathBuf], jobs: usize, size_of: &dyn Fn(usize) -> u64) -> WordCounts {
    if files.len() < 2 || jobs < 2 {
        let mut scratch = WorkerScratch::default();
        // #[gamma::skip(expr.decrement, expr.increment, tag = "native-boundary", reason = "read_source_within rejects anything over MAX_FILE_BYTES before it compares the reservation, so one byte more or less differs only for a file of exactly 256 MiB or one that grows while it is read, which no portable test creates.")]
        return merge_tallies(files.iter().map(|path| tally_one(profile, path, MAX_FILE_BYTES, &mut scratch)));
    }

    thread::scope(|scope| {
        // #[gamma::skip(call.replace_with_default, call_result.default, tag = "timeout", reason = "A zero capacity gives a rendezvous channel and a zero in-flight budget, so no task is ever sent and the count waits forever for results.")]
        // #[gamma::skip(expr.decrement, expr.increment, tag = "performance-only", reason = "This branch has at least two jobs, so one more or one fewer still sizes both channels and the in-flight budget at sixteen or more; every task is still sent and every result merged in whatever order it arrives, so only buffering and throughput differ.")]
        let capacity = batch_size(jobs);
        // #[gamma::skip(expr.decrement, expr.increment, tag = "performance-only", reason = "capacity is at least thirty-two here and fill_pipeline handles a full queue by waiting for the next result, so one slot more or less only changes how far the caller runs ahead of the workers.")]
        let (tasks_tx, tasks_rx) = bounded::<(usize, u64)>(capacity);
        // #[gamma::skip(expr.decrement, expr.increment, tag = "performance-only", reason = "The caller receives every result one at a time, so the result channel's capacity only changes how far workers run ahead of counting.")]
        let (results_tx, results_rx) = bounded::<(usize, WordCounts)>(capacity);
        // #[gamma::skip(literal.int_increment, range.exclusive_to_inclusive, expr.decrement, expr.increment, iter.min_to_max, tag = "performance-only", reason = "With at least two jobs and two files each of these still spawns at least one worker, every worker drains the same task queue, and the caller merges every result whichever worker produced it, so only the number of threads differs.")]
        for _worker in 0..jobs.min(files.len()) {
            let tasks = tasks_rx.clone();
            let results = results_tx.clone();
            let _worker = scope.spawn(move || tally_worker(profile, files, &tasks, &results));
        }
        drop(results_tx);

        // #[gamma::skip(expr.increment, tag = "equivalent", reason = "Retained only indexes sizes for files below the file count, so one extra slot stays zero and is never read.")]
        let mut retained = Retained::new(files.len(), size_of);
        let mut counts = WordCounts::default();
        // #[gamma::skip(literal.int_increment, tag = "timeout", reason = "Starting the cursor at one never sends the first file, so the count waits forever for its result.")]
        let mut next_to_send = 0;
        let mut counted = 0;
        // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, tag = "equivalent", reason = "This is only an expect message, shown if a channel disconnects, which cannot happen: the task receiver lives in this scope and each worker keeps a result sender until the task channel closes after the loop, aborting the process if it panics.")]
        let alive = "the task receiver lives in this scope and a panicking worker aborts the process, so neither channel disconnects";

        // Results arrive in any order, so the count of those received stands in for the reporting
        // pass's cursor: the files outstanding are those sent and not yet counted.
        // #[gamma::skip(stmt.delete_call, tag = "timeout", reason = "Without the first fill no task is sent, so the loop waits forever for a result.")]
        fill_pipeline(
            &tasks_tx,
            // #[gamma::skip(expr.decrement, tag = "equivalent", reason = "This branch has at least two files, so the first fill still queues at least one task, and every refill after a result passes the true file count, which queues the file left out here.")]
            files.len(),
            &mut next_to_send,
            counted,
            // #[gamma::skip(expr.decrement, expr.increment, tag = "performance-only", reason = "The budget only bounds how many tasks are in flight. capacity is at least thirty-two here, a task beyond the queue's room is released and retried after the next result, and results are merged in any order, so only how far the caller runs ahead differs.")]
            capacity,
            &mut retained,
        )
        .expect(alive);
        // #[gamma::skip(relational.lt_to_le, tag = "timeout", reason = "Waiting for one result more than there are files blocks forever on a channel the live senders never write to.")]
        while counted < files.len() {
            let (index, mine) = results_rx.recv().expect(alive);
            merge(&mut counts, mine);
            // #[gamma::skip(stmt.delete_call, tag = "timeout", reason = "Never releasing counted files exhausts the retention budget, after which nothing more is sent and the loop waits forever.")]
            retained.release(index);
            // #[gamma::skip(stmt.delete_assign, literal.int_decrement, tag = "timeout", reason = "A count that never advances waits for results forever.")]
            counted += 1;
            // #[gamma::skip(stmt.delete_call, tag = "timeout", reason = "Without refilling, files past the first batch are never sent and the loop waits forever for them.")]
            fill_pipeline(
                &tasks_tx,
                // #[gamma::skip(expr.decrement, tag = "timeout", reason = "One file too few is ever sent, so the loop waits forever for the last result.")]
                files.len(),
                &mut next_to_send,
                counted,
                // #[gamma::skip(expr.decrement, expr.increment, tag = "performance-only", reason = "The budget only bounds how many tasks are in flight. capacity is at least thirty-two here, so one slot fewer still lets each refill send whenever a result frees a slot, and results are merged in any order, so only how far the caller runs ahead differs.")]
                capacity,
                &mut retained,
            )
            .expect(alive);
        }
        drop(tasks_tx);

        counts
    })
}

fn tally_worker(profile: &dyn Profile, files: &[Utf8PathBuf], tasks: &Receiver<(usize, u64)>, results: &Sender<(usize, WordCounts)>) {
    let _abort = AbortOnPanic;
    let mut scratch = WorkerScratch::default();

    while let Ok((index, reserved)) = tasks.recv() {
        // #[gamma::skip(cond.always_false, tag = "timeout", reason = "These mutations timed out in the 2026-12-02 campaign: a worker that ignores a vanished result receiver keeps draining tasks nobody collects.")]
        if results
            .send((index, tally_one(profile, &files[index], reserved, &mut scratch)))
            .is_err()
        {
            break;
        }
    }
}

fn tally_one(profile: &dyn Profile, path: &Utf8Path, reserved: u64, scratch: &mut WorkerScratch) -> WordCounts {
    if let Ok(resolved) = profile.for_path(path)
        && let Ok(source) = read_source_within(path, reserved)
        && let Ok(ignores) = resolved.ignores()
        && let Ok(checker) = resolved.checker()
    {
        let language = resolved.language_for(path).unwrap_or(Language::PlainText);
        let mut findings = Vec::new();
        let _checked = SourceChecker {
            checker,
            config: &resolved.config,
            resolved: Some(&resolved),
            ignores,
            vocabulary: None,
            fuse_observations: true,
        }
        .check(Some(path), language, &source, scratch, &mut findings);
        // #[gamma::skip(stmt.delete_call, tag = "performance-only", reason = "A tally scratch is only ever passed back to tally_one, whose fused check empties observations before recording into them and never reads them, so skipping this only keeps the last file's observations allocated.")]
        scratch.observations.clear();
    }

    scratch.word_tally.take_counts()
}

/// The bytes reserved for each of `count` files when the fused pipeline may buffer every result
/// until the last is checked, or `None` when it may not. A file's check may not read beyond its
/// reservation.
///
/// The count is checked first, so a large selection is not inspected file by file just to be
/// turned away.
fn fused_reservations(count: usize, jobs: usize, size_of: &dyn Fn(usize) -> u64) -> Option<Vec<u64>> {
    if count > batch_size(jobs).saturating_mul(2).max(64) {
        return None;
    }
    let mut retained = Retained::new(count, size_of);
    (0..count).all(|index| retained.hold(index)).then_some(retained.sizes)
}

/// How much of the file at `path` a check holds in memory once it has read it.
///
/// A file that cannot be measured is reserved the most a check may read, so that a measurement
/// that fails only for a moment cannot under-reserve it.
fn source_size(path: &Utf8Path) -> u64 {
    // #[gamma::skip(iter.min_to_max, tag = "timeout", reason = "Reserving at least the per-file maximum for every file admits only two files within the retention budget, fewer than the workers the Barrier tests hold at once, so those tests wait forever.")]
    fs::metadata(path).map_or(MAX_FILE_BYTES, |metadata| {
        metadata.len().min(
            // #[gamma::skip(expr.decrement, tag = "native-boundary", reason = "Only a file of at least MAX_FILE_BYTES (256 MiB) is reserved one byte less: one of exactly that size then fails as grown, and a larger one is already rejected as over the limit while leaving one more byte of the budget to other files. No portable test creates such a file.")]
            // #[gamma::skip(expr.increment, tag = "equivalent", reason = "Every source_size result goes through Retained::hold, which caps it with min(MAX_FILE_BYTES) again, so a size one above the cap is held and reserved as the cap.")]
            MAX_FILE_BYTES,
        )
    })
}

/// The source the files sent to workers and not yet reported hold, kept within
/// [`MAX_RETAINED_BYTES`].
struct Retained<'a> {
    size_of: &'a dyn Fn(usize) -> u64,
    sizes: Vec<u64>,
    held: u64,
}

impl<'a> Retained<'a> {
    fn new(count: usize, size_of: &'a dyn Fn(usize) -> u64) -> Self {
        Self {
            size_of,
            sizes: vec![0; count],
            held: 0,
        }
    }

    // #[gamma::skip(fn_value.bool_false, iter.min_to_max, cond.always_true, cond.negate, relational.gt_to_lt, tag = "timeout", reason = "Refusing files that fit, or reserving at least the per-file maximum for each, admits too few files for the workers the Barrier tests hold at once, or none at all, so the run waits forever.")]
    /// Counts file `index` as held when its source fits alongside what is already held.
    fn hold(&mut self, index: usize) -> bool {
        let size = (self.size_of)(index).min(MAX_FILE_BYTES);
        let held = self.held.saturating_add(size);
        if held > MAX_RETAINED_BYTES {
            return false;
        }
        self.held = held;
        self.sizes[index] = size;
        true
    }

    /// The bytes held for file `index`, which its check may not read beyond.
    fn reserved(&self, index: usize) -> u64 {
        self.sizes[index]
    }

    // #[gamma::skip(fn_value.unit, parameter.default_shadow, assign.sub_to_add, stmt.delete_assign, tag = "timeout", reason = "Releasing nothing, the wrong file, or growing the held total exhausts the retention budget, after which no further file is admitted and the run waits forever.")]
    /// Stops counting file `index`, whose result has been reported.
    fn release(&mut self, index: usize) {
        self.held -= core::mem::take(&mut self.sizes[index]);
    }
}

/// What a run does not want to hear about.
///
/// Both of these withdraw findings a check really did produce, and both do it for the same reason:
/// a report nobody can act on is a report people stop reading. They are applied together, and
/// before anything is counted, so that the summary and the exit status agree with the output.
#[derive(Debug, Default)]
pub(crate) struct Filters<'a> {
    /// Findings the project has agreed to carry.
    pub baseline: Option<&'a Baseline>,

    /// What a caller-supplied diff touched, when the run was restricted to one.
    pub diff: Option<&'a Diff>,

    /// Whole-tree word counts used for variant reporting.
    pub vocabulary: Option<&'a Vocabulary>,

    /// When true, vocabulary is built inline during checking (fused pipeline) instead of from
    /// a pre-computed [`Vocabulary`]. The execute function will buffer results and finalize
    /// variant findings after all files have been checked.
    pub fuse_variants: bool,
}

impl Filters<'_> {
    /// Drops the findings this run was not asking about.
    pub(crate) fn withdraw(&self, path: &Utf8Path, source: &str, findings: &mut Vec<Finding>, line_index: &LineIndex<'_>) {
        // The baseline goes first so that it sees, and records a match for, every finding in the
        // file, including those the diff then withdraws; otherwise a run restricted to a diff would
        // report entries on untouched lines as no longer produced.
        if let Some(baseline) = self.baseline {
            baseline.retain_admitted(path, source, findings);
        }

        if let Some(diff) = self.diff {
            findings.retain(|finding| {
                if finding.kind() == SegmentKind::FileName {
                    diff.touches(path)
                } else {
                    diff.touches_line(path, line_index.locate(finding.span().start).line)
                }
            });
        }
    }
}

/// How many files are checked before anything is reported.
///
/// Large enough that every thread has work even when files vary wildly in size, small enough that
/// the memory held is bounded and the first output appears quickly.
// #[gamma::skip(fn_value.one, fn_value.zero, parameter.default_shadow, tag = "timeout", reason = "Each of these shrinks the in-flight budget to zero, one, or sixteen tasks, fewer than the workers the Barrier tests hold at once, so those tests wait forever.")]
// #[gamma::skip(literal.int_to_zero, tag = "timeout", reason = "A zero multiplier gives rendezvous channels and a zero in-flight budget, so no task is ever sent and the run waits forever.")]
fn batch_size(jobs: usize) -> usize {
    // #[gamma::skip(iter.max_to_min, tag = "timeout", reason = "min(1) caps every batch at sixteen tasks, below the in-flight count the Barrier tests need for all their workers to meet, so they wait forever.")]
    jobs.max(
        // #[gamma::skip(literal.int_decrement, tag = "equivalent", reason = "Every caller passes at least one job, so max(0) and max(1) return the same value.")]
        // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "check_parallel, fused_check_parallel and tally_admitting's parallel branch run only with at least two jobs, where max(1) and max(2) agree; fused_reservations with fewer jobs compares against max(2 * batch, 64), which is 64 either way.")]
        1,
    )
    .saturating_mul(16)
}

/// How many threads to check with when the caller has no opinion.
///
/// Capped, because past a point the run is waiting on the file system rather than on the checker,
/// and a machine with ninety-six cores has no use for ninety-six threads reading small files.
// #[gamma::skip(fn_value.one, fn_value.zero, tag = "performance-only", reason = "This only picks the default worker count when the caller gives none; every worker count checks the same files and reports them in path order, and zero selects the sequential path.")]
pub(crate) fn available_threads() -> usize {
    // #[gamma::skip(expr.decrement, expr.increment, fallback.map_or_to_default, iter.min_to_max, literal.int_decrement, literal.int_increment, literal.int_to_one, literal.int_to_zero, tag = "performance-only", reason = "This only picks the default worker count when the caller gives none; every worker count checks the same files and reports them in path order, and zero selects the sequential path.")]
    thread::available_parallelism().map_or(1, NonZero::get).min(16)
}

type Outcome = Result<(String, Vec<Finding>), String>;

/// Resolves the settings for one file and checks it.
///
/// Settings are resolved per file, because an `[[overrides]]` block that matches this one may
/// change what is checked in it. A failure here is about this file — a word list it names that
/// cannot be read — so it is reported like an unreadable file rather than ending the run.
fn check_one(context: FileCheckContext<'_>, path: &Utf8Path, reserved: u64, scratch: &mut WorkerScratch) -> Checked {
    let resolved = match context.profile.for_path(path) {
        Ok(resolved) => resolved,
        Err(error) => {
            return Checked {
                name: None,
                contents: Err(error.to_string()),
                warnings: std::mem::take(&mut scratch.cache_warnings),
                word_counts: None,
                observed: None,
            };
        }
    };

    // A findings-cache hit would skip the checker callback that tallies and observes words.
    let effective_cache = if context.tally_words { None } else { context.cache };
    let mut name = None;
    let contents = check_resolved_file_with_fused(
        &resolved,
        path,
        reserved,
        context.vocabulary,
        scratch,
        effective_cache,
        context.tally_words,
        Some(&mut name),
    );

    let word_counts = context.tally_words.then(|| scratch.word_tally.take_counts());
    let observed = context.tally_words.then(|| Observed {
        resolved,
        words: core::mem::take(&mut scratch.observations),
    });

    Checked {
        name,
        contents,
        warnings: std::mem::take(&mut scratch.cache_warnings),
        word_counts,
        observed,
    }
}

/// What checking one file produced: its contents, and its name if that was checked too.
struct Checked {
    /// Reported as a unit of its own, whose source is the name rather than the file, because a
    /// finding's span indexes into the text it was found in and a name has no position in the
    /// file. Kept out of [`check_file`] for the same reason: `spellotron fix` verifies every span
    /// against the file it is about to rewrite, and a span that does not point into the file would
    /// make it refuse the whole thing.
    name: Option<(String, Vec<Finding>)>,

    contents: Outcome,
    warnings: Vec<String>,

    /// Per-file word counts collected during a fused variant pipeline. Present only when the run
    /// is building vocabulary inline rather than from a separate pre-pass.
    word_counts: Option<crate::vocabulary::WordCounts>,

    /// Per-file word observations captured during a fused variant pipeline. After the whole-tree
    /// vocabulary is complete, these are resolved into variant findings without re-extraction,
    /// re-tokenization, or re-checking.
    observed: Option<Observed>,
}

/// The words a fused check observed in one file, with the settings it checked them under.
struct Observed {
    resolved: Arc<Resolved>,
    words: Vec<WordObservation>,
}

#[derive(Clone, Copy)]
struct CacheContext<'a> {
    root: &'a Utf8Path,
    cache: &'a FindingsCache,
}

#[derive(Clone, Copy)]
struct FileCheckContext<'a> {
    profile: &'a dyn Profile,
    vocabulary: Option<&'a Vocabulary>,
    cache: Option<CacheContext<'a>>,
    /// When true, each file's check also tallies words for later vocabulary construction.
    tally_words: bool,
}

#[derive(Default)]
struct WorkerScratch {
    check: CheckScratch,
    diagnostics: Vec<Diagnostic>,
    variant_findings: Vec<Finding>,
    name_misspellings: Vec<Misspelling>,
    name_suggestions: Vec<String>,
    cache_warnings: Vec<String>,
    view_segments: Vec<Segment>,
    word_tally: WordTally,
    /// Per-file word observations for deferred variant resolution (fused pipeline only).
    observations: Vec<WordObservation>,
}

impl WorkerScratch {
    fn clear(&mut self) {
        // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "SourceChecker::check drains every diagnostic it produces, so the buffer is already empty here.")]
        self.diagnostics.clear();
        // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "SourceChecker::check empties variant_findings before it collects into them and drains them afterwards, so leftovers are never read.")]
        self.variant_findings.clear();
        self.name_misspellings.clear();
        // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "check_into empties the suggestions buffer before every suggestion search, so leftovers are never read.")]
        self.name_suggestions.clear();
        // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "Only the editor clears its scratch this way, and an editor check never reads the findings cache, so cache_warnings stays empty.")]
        self.cache_warnings.clear();
        // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "Both editor entry points refill view_segments only after emptying it: word_at clears it itself and SourceChecker::check clears it before extracting.")]
        self.view_segments.clear();
    }

    // #[gamma::skip(fn_value.unit, stmt.delete_assign, tag = "performance-only", reason = "Only EditorScratch::reset calls this, to release memory before a configuration reload. Every editor check and hover first runs clear(), which empties what they read; the engine empties its diagnostics on entry and scopes its verdict memo to the checker it is given; observations and word_tally are written only by fused checks, which an editor never runs. Keeping the old buffers only keeps their capacity.")]
    fn reset(&mut self) {
        // #[gamma::skip(assign_value.default, tag = "equivalent", reason = "The replacement assigns Default::default(), which for this type is Self::default().")]
        *self = Self::default();
    }
}

/// Checks the file's own name when the configured scope includes `filename`.
///
/// The name rather than the path: a directory is spelled once and reported once per file beneath
/// it otherwise, which turns a single misspelling into hundreds of findings. The extension is left
/// in — it is part of the name, and the dictionary's short-fragment policy already ignores it.
fn check_name(checker: &WordChecker, config: &Config, path: &Utf8Path, scratch: &mut WorkerScratch) -> Option<(String, Vec<Finding>)> {
    if !config.checks(SegmentKind::FileName) {
        return None;
    }

    let name = path.file_name()?;

    let mut words = Vec::new();

    // The tokenizer discards any run containing a full stop, because in prose that is a dotted
    // name such as `build.rs` rather than a word. A file name is nothing but such a run, so the
    // stops are blanked out first. A space occupies exactly the byte the stop did, which keeps
    // every span pointing at the same character of the real name.
    let separated = name.replace('.', " ");

    checker.check_into(
        &separated,
        0,
        &mut scratch.name_misspellings,
        &mut words,
        &mut scratch.name_suggestions,
    );
    if scratch.name_misspellings.is_empty() {
        return None;
    }

    let findings = scratch
        .name_misspellings
        .drain(..)
        .map(|misspelling| Finding::spelling(SegmentKind::FileName, misspelling))
        .collect();

    Some((name.to_owned(), findings))
}

#[cfg(test)]
mod tests {
    #[test]
    fn disk_checks_sort_broken_links_before_later_spelling_findings() {
        let path = regression_fixture()
            .parent()
            .expect("project fixtures have a parent directory")
            .join("arbitration.md");
        let resolved = fixed().for_path(&path).expect("fixed profile resolves");
        let (source, findings) =
            check_resolved_file_with(&resolved, &path, None, &mut WorkerScratch::default(), None).expect("fixture is readable");
        assert_eq!(words(&findings), ["absent", "qiuck"]);
        assert_eq!(findings[0].reason(), FindingReason::Link);
        assert_eq!(findings[1].reason(), FindingReason::Unknown);
        assert_eq!(findings[0].span().start, source.find("absent").expect("fixture contains the link"));
        assert_eq!(findings[1].span().start, source.find("qiuck").expect("fixture contains the typo"));
    }

    #[test]
    fn regression_disk_markdown_combines_link_and_spelling_findings_in_source_order() {
        let path = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("README.md");
        let resolved = fixed().for_path(&path).expect("fixed profile resolves");
        let (_source, findings) =
            check_resolved_file_with(&resolved, &path, None, &mut WorkerScratch::default(), None).expect("checked-in README is readable");
        assert!(
            findings
                .iter()
                .any(|finding| finding.reason() == FindingReason::Link && finding.word() == "../../LICENSE")
        );
        assert!(findings.windows(2).all(|pair| pair[0].span().start <= pair[1].span().start));
    }

    fn regression_fixture() -> Utf8PathBuf {
        Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("cargo-spellotron")
            .join("tests")
            .join("fixtures")
            .join("project")
    }

    #[test]
    fn regression_nonfused_file_checks_use_cache_without_capturing_observations() {
        use super::{check_one, check_resolved_file_with_fused};

        let output = tempfile::tempdir().expect("native cache output directory is available");
        let directory = Utf8PathBuf::from_path_buf(output.path().to_owned()).expect("test output path is UTF-8");
        let root = regression_fixture();
        let path = root.join("src.rs");
        let profile = fixed();
        let resolved = profile.for_path(&path).expect("fixed profile resolves");
        let cache = FindingsCache::in_directory(directory);
        let context = CacheContext {
            root: &root,
            cache: &cache,
        };
        let mut scratch = WorkerScratch::default();
        check_resolved_file_with_fused(&resolved, &path, MAX_FILE_BYTES, None, &mut scratch, Some(context), false, None)
            .expect("cold file check");
        check_resolved_file_with_fused(&resolved, &path, MAX_FILE_BYTES, None, &mut scratch, Some(context), false, None)
            .expect("warm file check");
        assert_eq!(cache.stats().hits, 1);
        check_resolved_file_with(&resolved, &path, None, &mut scratch, None).expect("ordinary wrapper");
        assert!(scratch.observations.is_empty());
        assert!(scratch.word_tally.take_counts().is_empty());
        let context = FileCheckContext {
            profile: &profile,
            vocabulary: None,
            cache: Some(context),
            tally_words: false,
        };
        let checked = check_one(context, &path, MAX_FILE_BYTES, &mut scratch);
        checked.contents.expect("nonfused cached file check succeeds");
        assert_eq!(cache.stats().hits, 2);
        assert!(checked.observed.is_none());
    }

    #[test]
    fn regression_successfully_opened_run_cache_is_used_for_output_entries() {
        let output = tempfile::tempdir().expect("native cache output directory is available");
        let directory = Utf8PathBuf::from_path_buf(output.path().to_owned())
            .expect("test output path is UTF-8")
            .join("cache");
        let root = regression_fixture();
        let profile = CachedProfile {
            root: root.clone(),
            fixed: fixed(),
        };
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();
        let summary = execute_with_cache(
            &mut host,
            &mut reporter,
            &profile,
            &[root.join("src.rs")],
            1,
            &Filters::default(),
            &mut |_root| Some(Ok(FindingsCache::in_directory(directory.clone()))),
        )
        .expect("native check succeeds");
        assert_eq!(summary.files_checked, 1);
        assert!(
            fs::read_dir(&directory)
                .expect("cache entry directory was created")
                .next()
                .is_some()
        );
        assert!(host.errors().is_empty(), "{}", host.errors());
    }

    #[test]
    fn regression_supplied_vocabulary_reaches_regular_file_check() {
        let path = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("corrections")
            .join("regional.csv");
        let mut tally = WordTally::default();
        let mut lines = TallyLines::new("catalog catalog catalog catalogue");
        for offset in [0, 8, 16] {
            tally.observe("catalog", offset, &path, &mut lines);
        }
        tally.observe("catalogue", 24, &path, &mut lines);
        let vocabulary = Vocabulary::from_counts(tally.take_counts());
        let profile = Fixed::new(
            Config {
                report_english_variants: true,
                ..Config::default()
            },
            checker(),
        );
        let resolved = profile.for_path(&path).expect("fixed profile resolves");
        let (_source, findings) = super::check_file_resolved(&resolved, &path, Some(&vocabulary)).expect("checked-in CSV is readable");
        assert!(
            findings
                .iter()
                .any(|finding| finding.word() == "catalogue" && matches!(finding.reason(), crate::report::FindingReason::Variant))
        );
    }

    #[test]
    fn regression_resolved_file_view_errors_remain_returned_errors() {
        use crate::config::raw::RawView;
        use crate::views::ViewRule;

        let path = regression_fixture().join("src.rs");
        let config = Config {
            views: vec![
                ViewRule::compile(&RawView {
                    paths: vec![String::from("*.rs")],
                    format: Some(String::from("json")),
                    select: Vec::new(),
                })
                .expect("JSON view is valid"),
            ],
            ..Config::default()
        };
        let resolved = Fixed::new(config, checker()).for_path(&path).expect("fixed profile resolves");
        let error = check_resolved_file_with(&resolved, &path, None, &mut WorkerScratch::default(), None)
            .expect_err("checked-in Rust fixture is not JSON");
        assert_ne!(error, "");
    }

    #[test]
    fn regression_fused_small_run_does_not_repeat_profile_resolution_for_a_prepass() {
        struct Counted {
            fixed: Fixed,
            calls: AtomicUsize,
        }
        impl Profile for Counted {
            fn for_path(&self, path: &Utf8Path) -> Result<Arc<Resolved>, Error> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                self.fixed.for_path(path)
            }
            fn cache_root(&self) -> Option<&Utf8Path> {
                None
            }
        }
        for (count, jobs) in [(1, 1), (65, 3)] {
            let profile = Counted {
                fixed: fixed(),
                calls: AtomicUsize::new(0),
            };
            let files = vec![regression_fixture().join("src.rs"); count];
            execute_with_cache(
                &mut BufferHost::new(),
                &mut TextReporter::new(),
                &profile,
                &files,
                jobs,
                &Filters {
                    fuse_variants: true,
                    ..Filters::default()
                },
                &mut |_root| panic!("profile has no cache root"),
            )
            .expect("one fused checking pass plus deferred resolution");
            assert_eq!(
                profile.calls.load(Ordering::Relaxed),
                count,
                "the deferred resolution reuses each file's settings"
            );
        }
    }

    #[test]
    fn regression_default_and_fallback_jobs_dispatch_file_checks_to_workers() {
        struct Counted {
            fixed: Fixed,
            caller: ThreadId,
            caller_checks: AtomicUsize,
        }
        impl Profile for Counted {
            fn for_path(&self, path: &Utf8Path) -> Result<Arc<Resolved>, Error> {
                if thread::current().id() == self.caller {
                    self.caller_checks.fetch_add(1, Ordering::Relaxed);
                }
                self.fixed.for_path(path)
            }
            fn cache_root(&self) -> Option<&Utf8Path> {
                None
            }
        }
        let profile = Counted {
            fixed: fixed(),
            caller: thread::current().id(),
            caller_checks: AtomicUsize::new(0),
        };
        let files = vec![regression_fixture().join("src.rs"); 2];
        execute_with_cache(
            &mut BufferHost::new(),
            &mut TextReporter::new(),
            &profile,
            &files,
            0,
            &Filters::default(),
            &mut |_root| panic!("profile has no cache root"),
        )
        .expect("default jobs check");
        let expected = if super::available_threads() > 1 { 0 } else { 2 };
        assert_eq!(profile.caller_checks.swap(0, Ordering::Relaxed), expected);
        super::execute_fused_fallback(
            &mut BufferHost::new(),
            &mut TextReporter::new(),
            &profile,
            &files,
            2,
            &Filters::default(),
            &mut Summary::default(),
        )
        .expect("two-worker fallback");
        assert_eq!(
            profile.caller_checks.load(Ordering::Relaxed),
            0,
            "workers count and check every file"
        );
    }

    #[test]
    fn regression_fallback_reports_variants_by_each_files_settings_not_the_first_files() {
        use super::execute_fused_fallback;
        struct DifferentSettings {
            variants: Fixed,
            ordinary: Fixed,
        }
        impl Profile for DifferentSettings {
            fn for_path(&self, path: &Utf8Path) -> Result<Arc<Resolved>, Error> {
                if path.extension() == Some("csv") {
                    self.variants.for_path(path)
                } else {
                    self.ordinary.for_path(path)
                }
            }
            fn cache_root(&self) -> Option<&Utf8Path> {
                None
            }
        }
        let profile = DifferentSettings {
            variants: Fixed::new(
                Config {
                    report_english_variants: true,
                    ..Config::default()
                },
                checker(),
            ),
            ordinary: fixed(),
        };
        let files = [
            regression_fixture().join("src.rs"),
            Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("corrections")
                .join("regional.csv"),
        ];
        let mut host = BufferHost::new();
        let mut summary = Summary::default();
        execute_fused_fallback(
            &mut host,
            &mut TextReporter::new(),
            &profile,
            &files,
            1,
            &Filters::default(),
            &mut summary,
        )
        .expect("fallback checks repository fixtures");
        assert!(host.output().contains("variant: `catalog`"), "{}", host.output());
    }

    /// Reports English variants everywhere except under `vendor`.
    struct VendoredVariants {
        reported: Fixed,
        vendored: Fixed,
    }

    impl VendoredVariants {
        fn new() -> Self {
            Self {
                reported: Fixed::new(
                    Config {
                        report_english_variants: true,
                        ..Config::default()
                    },
                    checker(),
                ),
                vendored: fixed(),
            }
        }
    }

    impl Profile for VendoredVariants {
        fn for_path(&self, path: &Utf8Path) -> Result<Arc<Resolved>, Error> {
            if path.components().any(|component| component.as_str() == "vendor") {
                self.vendored.for_path(path)
            } else {
                self.reported.for_path(path)
            }
        }

        fn cache_root(&self) -> Option<&Utf8Path> {
            None
        }
    }

    fn variants_fixture() -> Utf8PathBuf {
        Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("variants")
    }

    /// Enough files to take the two-pass fallback with one or two jobs.
    fn variants_tree() -> Vec<Utf8PathBuf> {
        let root = variants_fixture();
        let mut files = vec![root.join("catalog.txt"), root.join("catalogue.txt")];
        files.extend(std::iter::repeat_n(root.join("filler.txt"), 62));
        files.push(root.join("vendor").join("catalogue.txt"));
        files
    }

    fn variant_run(files: &[Utf8PathBuf], jobs: usize, baseline: Option<&crate::baseline::Baseline>) -> String {
        let mut host = BufferHost::new();
        execute_with_cache(
            &mut host,
            &mut crate::report::JsonReporter::new(),
            &VendoredVariants::new(),
            files,
            jobs,
            &Filters {
                baseline,
                fuse_variants: true,
                ..Filters::default()
            },
            &mut |_| panic!("profile has no cache root"),
        )
        .expect("checked-in fixtures are readable");
        assert!(host.errors().is_empty(), "{}", host.errors());
        host.output().to_owned()
    }

    /// Each reported finding's path and word, in report order.
    fn reported_words(json: &str) -> Vec<(String, String)> {
        let report: serde_json::Value = serde_json::from_str(json).expect("the JSON reporter writes JSON");
        report["files"]
            .as_array()
            .expect("the report lists files")
            .iter()
            .flat_map(|file| {
                let path = file["path"].as_str().expect("paths are strings");
                file["findings"]
                    .as_array()
                    .expect("each file lists findings")
                    .iter()
                    .map(move |finding| (path.to_owned(), finding["word"].as_str().expect("words are strings").to_owned()))
            })
            .collect()
    }

    #[test]
    fn a_span_is_covered_only_by_a_skipped_stretch_it_overlaps() {
        let ignored = [2..4, 6..9, 12..13];
        let cases = [
            ((0, 2), false),
            ((1, 3), true),
            ((3, 3), true),
            ((4, 6), false),
            ((5, 7), true),
            ((8, 12), true),
            ((9, 12), false),
            ((12, 20), true),
            ((13, 20), false),
        ];

        for ((start, end), expected) in cases {
            assert_eq!(super::covered(&ignored, Span::new(start, end)), expected, "{start}..{end}");
        }
    }

    #[test]
    fn variant_findings_do_not_depend_on_the_pipeline_or_job_count() {
        let files = variants_tree();
        let expected = variant_run(&files, 16, None);
        let reported = reported_words(&expected);
        // The suppressed `catalog` is not counted, so `catalogue` is the majority; the vendored
        // file is counted but its own setting keeps it from being reported.
        assert_eq!(reported.len(), 1, "{expected}");
        assert!(reported[0].0.ends_with("catalog.txt"), "{expected}");
        assert_eq!(reported[0].1, "catalog");
        for jobs in [1, 2, 3] {
            assert_eq!(variant_run(&files, jobs, None), expected, "{jobs} jobs");
        }
        let tie = reported_words(&variant_run(&files[..2], 1, None));
        assert_eq!(tie.len(), 1, "{tie:?}");
        assert_eq!(
            tie[0].1, "Catalogue",
            "a tie goes to `catalog`, and the report keeps the case written"
        );
    }

    #[test]
    fn a_baseline_recorded_by_one_pipeline_covers_the_variants_of_the_other() {
        let files = variants_tree();
        for (record, apply) in [(1, 16), (16, 1)] {
            let mut recorder = crate::baseline::Recorder::new(variants_fixture());
            execute_with_cache(
                &mut BufferHost::new(),
                &mut recorder,
                &VendoredVariants::new(),
                &files,
                record,
                &fused(),
                &mut |_| panic!("profile has no cache root"),
            )
            .expect("checked-in fixtures are readable");
            assert_eq!(recorder.len(), 1);
            let baseline = crate::baseline::Baseline::parse(&recorder.render(), Utf8Path::new("baseline.txt"), variants_fixture())
                .expect("a recorded baseline parses");
            let report: serde_json::Value =
                serde_json::from_str(&variant_run(&files, apply, Some(&baseline))).expect("the JSON reporter writes JSON");
            assert_eq!(
                report["summary"]["findings"], 0,
                "recorded with {record} jobs, applied with {apply}"
            );
        }
    }

    #[test]
    fn sequential_parallel_and_fused_runs_write_the_same_report() {
        let project = regression_fixture();
        let variants = variants_fixture();
        let small = vec![
            project
                .parent()
                .expect("project fixtures have a parent directory")
                .join("arbitration.md"),
            project.join("src.rs"),
            variants.join("catalog.txt"),
            variants.join("catalogue.txt"),
            variants.join("vendor").join("catalogue.txt"),
        ];
        let profile = VendoredVariants::new();
        let reported = Config {
            report_english_variants: true,
            ..Config::default()
        };
        for files in [small, variants_tree()] {
            let vocabulary = Vocabulary::collect(&profile, &files, 1, &reported);
            let expected = variant_run(&files, 1, None);
            assert!(!reported_words(&expected).is_empty(), "{expected}");
            for jobs in [1, 3] {
                let mut host = BufferHost::new();
                execute_with_cache(
                    &mut host,
                    &mut crate::report::JsonReporter::new(),
                    &profile,
                    &files,
                    jobs,
                    &Filters {
                        vocabulary: Some(&vocabulary),
                        ..Filters::default()
                    },
                    &mut |_| panic!("profile has no cache root"),
                )
                .expect("checked-in fixtures are readable");
                assert_eq!(host.output(), expected, "{jobs} jobs against a counted vocabulary");
                assert_eq!(variant_run(&files, jobs, None), expected, "{jobs} fused jobs");
            }
        }
    }

    /// A profile that counts how often it resolves settings, in total and on the thread that made it.
    struct CountedProfile {
        fixed: Fixed,
        caller: ThreadId,
        total: AtomicUsize,
        on_caller: AtomicUsize,
    }

    impl CountedProfile {
        fn new() -> Self {
            Self {
                fixed: fixed(),
                caller: thread::current().id(),
                total: AtomicUsize::new(0),
                on_caller: AtomicUsize::new(0),
            }
        }

        fn take_counts(&self) -> (usize, usize) {
            (self.total.swap(0, Ordering::Relaxed), self.on_caller.swap(0, Ordering::Relaxed))
        }
    }

    impl Profile for CountedProfile {
        fn for_path(&self, path: &Utf8Path) -> Result<Arc<Resolved>, Error> {
            let _total = self.total.fetch_add(1, Ordering::Relaxed);
            if thread::current().id() == self.caller {
                let _on_caller = self.on_caller.fetch_add(1, Ordering::Relaxed);
            }
            self.fixed.for_path(path)
        }

        fn cache_root(&self) -> Option<&Utf8Path> {
            None
        }
    }

    fn copies_of_the_project_source(count: usize) -> Vec<Utf8PathBuf> {
        vec![regression_fixture().join("src.rs"); count]
    }

    fn fused() -> Filters<'static> {
        Filters {
            fuse_variants: true,
            ..Filters::default()
        }
    }

    #[test]
    fn ordinary_runs_check_on_the_calling_thread_only_without_two_files_and_two_jobs() {
        for (count, jobs, on_caller) in [(1, 2, 1), (2, 1, 2), (2, 2, 0)] {
            let profile = CountedProfile::new();
            execute_with_cache(
                &mut BufferHost::new(),
                &mut TextReporter::new(),
                &profile,
                &copies_of_the_project_source(count),
                jobs,
                &Filters::default(),
                &mut |_root| panic!("profile has no cache root"),
            )
            .expect("ordinary run succeeds");
            assert_eq!(profile.take_counts(), (count, on_caller), "{count} files with {jobs} jobs");
        }
    }

    #[test]
    fn fused_runs_choose_buffering_fallback_and_threads_by_file_and_job_count() {
        // Buffered fused runs resolve each file once, where it is checked, and reuse those settings
        // to resolve its variants; the fallback resolves each file to count words and again to check
        // it. The small cases come first, so a path choice that would send many files to a single
        // parallel worker fails an assertion before it can block.
        let cases = [
            (1, 2, (1, 1)),
            (2, 1, (2, 2)),
            (2, 2, (2, 0)),
            (64, 1, (64, 64)),
            (65, 1, (130, 130)),
            (65, 2, (130, 0)),
            (65, 3, (65, 0)),
        ];
        for (count, jobs, expected) in cases {
            let profile = CountedProfile::new();
            execute_with_cache(
                &mut BufferHost::new(),
                &mut TextReporter::new(),
                &profile,
                &copies_of_the_project_source(count),
                jobs,
                &fused(),
                &mut |_root| panic!("profile has no cache root"),
            )
            .expect("fused run succeeds");
            assert_eq!(profile.take_counts(), expected, "{count} files with {jobs} jobs");
        }
    }

    #[test]
    fn the_fused_fallback_counts_and_checks_on_the_calling_thread_only_without_two_files_and_two_jobs() {
        for (count, jobs, on_caller) in [(1, 2, 2), (2, 1, 4), (2, 2, 0)] {
            let profile = CountedProfile::new();
            super::execute_fused_fallback(
                &mut BufferHost::new(),
                &mut TextReporter::new(),
                &profile,
                &copies_of_the_project_source(count),
                jobs,
                &Filters::default(),
                &mut Summary::default(),
            )
            .expect("fallback succeeds");
            assert_eq!(profile.take_counts(), (2 * count, on_caller), "{count} files with {jobs} jobs");
        }
    }

    #[test]
    fn a_closed_output_stream_fails_every_run_shape() {
        let source = copies_of_the_project_source(1);
        let error = execute_with_cache(
            &mut BrokenHost::new(),
            &mut TextReporter::new(),
            &fixed(),
            &source,
            1,
            &fused(),
            &mut |_root| panic!("profile has no cache root"),
        )
        .expect_err("a fused run reports into a closed stream");
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);

        let error = execute_with_cache(
            &mut BrokenHost::new(),
            &mut TextReporter::new(),
            &fixed(),
            &[],
            1,
            &Filters::default(),
            &mut |_root| panic!("profile has no cache root"),
        )
        .expect_err("an empty run still finishes its report");
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);

        for jobs in [1, 2] {
            let error = super::execute_fused_fallback(
                &mut BrokenHost::new(),
                &mut TextReporter::new(),
                &fixed(),
                &copies_of_the_project_source(2),
                jobs,
                &Filters::default(),
                &mut Summary::default(),
            )
            .expect_err("the fallback reports into a closed stream");
            assert_eq!(error.kind(), io::ErrorKind::BrokenPipe, "{jobs} jobs");
        }
    }

    #[test]
    fn a_fused_run_checks_files_afresh_even_when_the_cache_holds_them() {
        let output = tempfile::tempdir().expect("native cache output directory is available");
        let directory = Utf8PathBuf::from_path_buf(output.path().to_owned()).expect("test output path is UTF-8");
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("corrections");
        let profile = CachedProfile {
            root: root.clone(),
            fixed: Fixed::new(
                Config {
                    report_english_variants: true,
                    ..Config::default()
                },
                checker(),
            ),
        };
        let files = [root.join("regional.csv")];
        for (filters, variant_reported) in [(Filters::default(), false), (fused(), true)] {
            let mut host = BufferHost::new();
            execute_with_cache(&mut host, &mut TextReporter::new(), &profile, &files, 1, &filters, &mut |_root| {
                Some(Ok(FindingsCache::in_directory(directory.clone())))
            })
            .expect("checked-in CSV is checked");
            assert_eq!(host.output().contains("variant: `catalog`"), variant_reported, "{}", host.output());
        }
    }

    #[test]
    fn variant_observations_need_both_spellings_in_the_dictionary() {
        let path = Utf8Path::new("terms.md");
        let mut tally = WordTally::default();
        let mut lines = TallyLines::new("catalog catalog catalogue");
        for (word, offset) in [("catalog", 0), ("catalog", 8), ("catalogue", 16)] {
            tally.observe(word, offset, path, &mut lines);
        }
        let vocabulary = Vocabulary::from_counts(tally.take_counts());
        let observation = WordObservation {
            span: Span::new(0, 9),
            kind: SegmentKind::Prose,
        };

        for (known, reported) in [("catalog", false), ("catalogue", false), ("catalog\ncatalogue", true)] {
            let dictionary = Dictionary::new(AFF, &format!("{}\n{known}\n", known.lines().count())).expect("the test dictionary loads");
            let checker = WordChecker::new(dictionary, Policy::new());

            let mut found = Vec::new();
            let mut tokens = Vec::new();
            checker.check_into("catalogue", 0, &mut found, &mut tokens, &mut Vec::new());
            assert_eq!(
                super::variant_finding(&checker, Some(vocabulary.variants()), tokens[0].text(), tokens[0].span(), |_span| {
                    false
                })
                .is_some(),
                reported,
                "dictionary {known:?}"
            );

            let profile = Fixed::new(
                Config {
                    report_english_variants: true,
                    ..Config::default()
                },
                checker,
            );
            let mut findings = Vec::new();
            let resolved = profile.for_path(path).expect("fixed profile resolves");
            super::resolve_variant_observations(&resolved, "catalogue", &vocabulary, from_ref(&observation), &mut findings);
            assert_eq!(findings.len(), usize::from(reported), "dictionary {known:?}");
        }

        let unrequested = fixed();
        let resolved = unrequested.for_path(path).expect("fixed profile resolves");
        let mut findings = Vec::new();
        super::resolve_variant_observations(&resolved, "catalogue", &vocabulary, from_ref(&observation), &mut findings);
        assert_eq!(findings, [], "settings that do not ask for variants get none");
    }

    #[test]
    fn arbitration_sorts_by_position_and_keeps_the_strongest_reason_at_a_span() {
        let unknown = |word: &str, start: usize| {
            Finding::spelling(
                SegmentKind::Prose,
                Misspelling::new(word, Span::new(start, start + word.len()), &[]),
            )
        };
        let mut findings = vec![
            unknown("qiuck", 10),
            Finding::variant(
                SegmentKind::Prose,
                VariantFinding::new("catalogue", Span::new(0, 9), "catalog", String::from("note")),
            ),
            unknown("catalogue", 0),
        ];

        super::arbitrate(&mut findings, 0);

        assert_eq!(words(&findings), ["catalogue", "qiuck"]);
        assert_eq!(findings[0].reason(), FindingReason::Unknown);
    }

    #[test]
    fn arbitration_leaves_findings_before_its_starting_index_alone() {
        let unknown = |word: &str, start: usize| {
            Finding::spelling(
                SegmentKind::Prose,
                Misspelling::new(word, Span::new(start, start + word.len()), &[]),
            )
        };
        let mut findings = vec![unknown("wrold", 20), unknown("qiuck", 0)];

        super::arbitrate(&mut findings, 1);

        assert_eq!(words(&findings), ["wrold", "qiuck"]);
    }

    #[test]
    fn arbitrating_appended_findings_into_arbitrated_ones_matches_arbitrating_them_all() {
        let unknown = |word: &str, start: usize| {
            Finding::spelling(
                SegmentKind::Prose,
                Misspelling::new(word, Span::new(start, start + word.len()), &[]),
            )
        };
        let variant = || {
            Finding::variant(
                SegmentKind::Prose,
                VariantFinding::new("catalogue", Span::new(0, 9), "catalog", String::from("note")),
            )
        };
        let mut findings = vec![variant(), unknown("qiuck", 10)];
        let head = findings.len();
        findings.extend([
            unknown("wrold", 20),
            unknown("catalogue", 0),
            variant(),
            unknown("qiuck", 10),
            unknown("teh", 5),
        ]);
        let mut whole = findings.clone();
        let outline = |findings: &[Finding]| {
            findings
                .iter()
                .map(|finding| (finding.span(), finding.reason()))
                .collect::<Vec<_>>()
        };

        super::arbitrate_into(&mut findings, head);
        super::arbitrate(&mut whole, 0);

        assert_eq!(words(&findings), ["catalogue", "teh", "qiuck", "wrold"]);
        assert_eq!(findings[0].reason(), FindingReason::Unknown);
        assert_eq!(outline(&findings), outline(&whole));
    }

    #[test]
    fn an_ignored_stretch_must_overlap_a_word_rather_than_touch_it() {
        let config = Config {
            skip_patterns: vec![String::from(r"\(\)")],
            ..Config::default()
        };

        let findings = check(&config, Language::PlainText, "qiuck() ()wrold");

        assert_eq!(words(&findings), ["qiuck", "wrold"]);
    }

    #[test]
    fn a_link_definition_reports_its_missing_target_as_a_link_rather_than_a_misspelling() {
        let path = regression_fixture()
            .parent()
            .expect("project fixtures have a parent directory")
            .join("definition.md");
        let resolved = fixed().for_path(&path).expect("fixed profile resolves");

        let (source, findings) =
            check_resolved_file_with(&resolved, &path, None, &mut WorkerScratch::default(), None).expect("fixture is readable");

        assert_eq!(words(&findings), ["qiuck", "wrold", "brwon"]);
        for (finding, word) in findings.iter().zip(["qiuck", "wrold", "brwon"]) {
            assert_eq!(finding.reason(), FindingReason::Link);
            assert_eq!(Some(finding.span().start), source.find(word));
        }
    }

    #[test]
    fn an_empty_file_is_read_as_empty_text() {
        let path = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("empty.patch");

        assert_eq!(super::read_source(&path), Ok(String::new()));
    }

    #[test]
    fn a_file_name_is_only_checked_when_asked_for_and_its_findings_point_into_the_name() {
        let path = Utf8Path::new("project/qiuck.md");
        let mut scratch = WorkerScratch::default();

        assert!(super::check_name(&checker(), &Config::default(), path, &mut scratch).is_none());

        let config = Config {
            segments: vec![SegmentKind::FileName],
            ..Config::default()
        };
        let (name, findings) = super::check_name(&checker(), &config, path, &mut scratch).expect("the name is misspelled");
        assert_eq!(name, "qiuck.md");
        assert_eq!(words(&findings), ["qiuck"]);
        assert_eq!(findings[0].span(), Span::new(0, 5));
        assert!(
            super::check_name(&checker(), &config, Utf8Path::new("project/quick_fox.rs"), &mut scratch).is_none(),
            "a correctly spelled name has nothing to report"
        );
    }

    #[test]
    fn a_diff_withdraws_name_findings_for_files_it_does_not_touch() {
        use crate::diff::Diff;

        let root = Utf8Path::new("/project");
        let mut diff = Diff::parse("--- a/other.md\n+++ b/other.md\n@@ -1 +1 @@\n-o\n+n\n").expect("well-formed patch");
        diff.resolve(root, &[root.join("other.md")]).expect("the patch path is selected");
        let filters = Filters {
            diff: Some(&diff),
            ..Filters::default()
        };
        let mut host = BufferHost::new();
        let mut summary = Summary::default();

        report_checked(
            &mut host,
            &mut TextReporter::new(),
            &filters,
            &mut summary,
            &root.join("qiuck.md"),
            Checked {
                name: Some((
                    String::from("qiuck.md"),
                    vec![Finding::spelling(
                        SegmentKind::FileName,
                        Misspelling::new("qiuck", Span::new(0, 5), &[]),
                    )],
                )),
                contents: Ok((String::new(), Vec::new())),
                warnings: Vec::new(),
                word_counts: None,
                observed: None,
            },
        )
        .expect("reported");

        assert_eq!(summary.findings, 0);
        assert!(!host.output().contains("qiuck"), "{}", host.output());
    }

    #[test]
    fn a_closed_error_stream_while_reporting_a_failure_is_returned() {
        let error = report_checked(
            &mut BrokenHost::with_broken_errors(),
            &mut TextReporter::new(),
            &Filters::default(),
            &mut Summary::default(),
            Utf8Path::new("broken.rs"),
            Checked {
                name: None,
                contents: Err(String::from("not readable")),
                warnings: Vec::new(),
                word_counts: None,
                observed: None,
            },
        )
        .expect_err("stderr is closed");

        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    fn editor_resolved() -> Arc<Resolved> {
        fixed().for_path(Utf8Path::new("notes.txt")).expect("fixed profile resolves")
    }

    #[test]
    fn an_editor_check_reports_only_the_current_buffer_and_gathers_no_vocabulary() {
        let resolved = editor_resolved();
        let path = Utf8Path::new("notes.txt");
        let mut scratch = EditorScratch::default();

        let findings = scratch
            .check(&resolved, path, Language::PlainText, "qiuck")
            .expect("valid settings");
        assert_eq!(words(findings), ["qiuck"]);
        assert!(scratch.worker.observations.is_empty());
        assert!(scratch.worker.word_tally.take_counts().is_empty());

        let findings = scratch.check(&resolved, path, Language::PlainText, "the").expect("valid settings");
        assert!(findings.is_empty(), "{:?}", words(findings));
    }

    #[test]
    fn repeated_hovers_do_not_accumulate_misspellings() {
        let resolved = editor_resolved();
        let mut scratch = EditorScratch::default();

        for _ in 0..2 {
            assert_eq!(
                scratch.word_at(&resolved, Utf8Path::new("notes.txt"), Language::PlainText, "qiuck", 0),
                Some(Span::new(0, 5))
            );
        }

        assert_eq!(scratch.worker.name_misspellings.len(), 1);
    }

    #[test]
    fn a_hover_finds_only_checked_words_under_the_offset() {
        use crate::config::raw::{RawSelect, RawView};
        use crate::views::ViewRule;

        let resolved = editor_resolved();
        let mut scratch = EditorScratch::default();
        assert_eq!(
            scratch.word_at(&resolved, Utf8Path::new("notes.txt"), Language::PlainText, "the quick", 3),
            None,
            "the offset just past a word is not on it"
        );
        assert_eq!(
            scratch.word_at(&resolved, Utf8Path::new("notes.txt"), Language::PlainText, "qiuck", 4),
            Some(Span::new(0, 5)),
            "the last character of a word at the end of its segment is on it"
        );
        let source = "let s = \"qiuck\";";
        assert_eq!(
            scratch.word_at(
                &resolved,
                Utf8Path::new("lib.rs"),
                Language::Rust,
                source,
                source.find("qiuck").expect("in source")
            ),
            None,
            "string literals are not checked by default"
        );

        let viewed = Fixed::new(
            Config {
                views: vec![
                    ViewRule::compile(&RawView {
                        paths: vec![String::from("*.json")],
                        format: Some(String::from("json")),
                        select: vec![RawSelect {
                            path: String::from("info.description"),
                            kind: String::from("prose"),
                            markdown: false,
                        }],
                    })
                    .expect("JSON view is valid"),
                ],
                ..Config::default()
            },
            checker(),
        );
        let path = Utf8Path::new("doc.json");
        let resolved = viewed.for_path(path).expect("fixed profile resolves");
        let source = r#"{"info": {"description": "the qiuck fox"}}"#;
        let start = source.find("qiuck").expect("in source");
        assert_eq!(
            scratch.word_at(&resolved, path, Language::Json, source, start),
            Some(Span::new(start, start + 5))
        );
    }

    use core::slice::from_ref;
    use std::collections::{BTreeMap, HashSet};
    use std::io::Cursor;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Condvar, Mutex, PoisonError};
    use std::thread::{self, ThreadId};
    use std::{fs, io};

    use camino::{Utf8Path, Utf8PathBuf};
    use cargo_spellotron_engine::{Dictionary, Language, Misspelling, Policy, SegmentKind, Span, WordChecker, WordList};
    use crossbeam_channel::bounded;
    use tempfile::TempDir;

    use super::{
        CacheContext, Checked, EditorScratch, FileCheckContext, Filters, MAX_FILE_BYTES, MAX_JOBS, MAX_RETAINED_BYTES, NameFindings,
        Retained, WordObservation, WorkerScratch, cache_key_matches, check_file, check_resolved_file_with, check_resolved_file_with_fused,
        check_resolved_file_with_key, check_source, check_worker, execute, execute_with_cache, io_error_string, plural_s,
        read_source_with_limit, receive_result, report_checked, send_task,
    };
    use crate::Error;
    use crate::config::Config;
    use crate::findings_cache::{self, FindingsCache, Lookup};
    use crate::host::{BrokenHost, BufferHost};
    use crate::profile::{Fixed, Profile, Resolved};
    use crate::report::{Finding, FindingReason, Summary, TextReporter};
    use crate::variants::VariantFinding;
    use crate::vocabulary::{TallyLines, Vocabulary, WordTally};

    #[test]
    fn link_io_errors_keep_their_message() {
        let message = io_error_string(io::Error::new(io::ErrorKind::PermissionDenied, "denied"));

        assert!(message.contains("denied"));
    }

    #[test]
    fn count_suffixes_distinguish_one_from_every_other_count() {
        assert_eq!(plural_s(1), "");
        assert_eq!(plural_s(0), "s");
        assert_eq!(plural_s(2), "s");
    }

    #[test]
    fn regression_source_check_returns_invalid_pattern_errors() {
        let config = Config {
            skip_patterns: vec![String::from("[")],
            ..Config::default()
        };
        let mut findings = Vec::new();
        let error = check_source(&checker(), &config, Language::PlainText, "the", &mut findings)
            .expect_err("invalid caller-supplied regex is an error");
        assert!(matches!(error, Error::Setting { key, .. } if key == "options.skip-patterns"));
        assert_eq!(findings, []);
    }

    #[test]
    fn regression_bounded_reader_accepts_exact_limit_and_consumes_only_one_sentinel() {
        for bytes in [b"abc".as_slice(), b"abcd", b"abcdef"] {
            let mut reader = Cursor::new(bytes);
            let result = read_source_with_limit(&mut reader, &mut Vec::new(), 3);
            if bytes.len() == 3 {
                assert_eq!(result, Ok(String::from("abc")));
            } else {
                assert!(result.expect_err("oversize source must be refused").contains("grew beyond 3 bytes"));
            }
            assert_eq!(
                reader.position(),
                u64::try_from(bytes.len().min(4)).expect("small input fits in u64")
            );
        }
        read_source_with_limit(&mut Cursor::new([0xff]), &mut Vec::new(), 3).expect_err("invalid UTF-8 must be rejected");
    }

    #[test]
    fn regression_bounded_reader_returns_input_errors_without_panicking() {
        struct Refuses;
        impl io::Read for Refuses {
            fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "scripted read failure"))
            }
        }
        let error = read_source_with_limit(&mut Refuses, &mut Vec::new(), 3).expect_err("reader fails");
        assert!(error.contains("scripted read failure"), "{error}");
    }

    #[test]
    fn regression_source_checker_clears_stale_findings_and_observes_only_when_fusing() {
        use super::SourceChecker;
        use crate::patterns;

        let config = Config::default();
        let checker = checker();
        let ignores = patterns::Ignores::compile(&[]).expect("empty patterns are valid");
        let mut scratch = WorkerScratch {
            variant_findings: check(&config, Language::PlainText, "qiuck"),
            ..WorkerScratch::default()
        };
        let mut findings = Vec::new();
        SourceChecker {
            checker: &checker,
            config: &config,
            resolved: None,
            ignores: &ignores,
            vocabulary: None,
            fuse_observations: false,
        }
        .check(
            Some(Utf8Path::new("source.txt")),
            Language::PlainText,
            "the",
            &mut scratch,
            &mut findings,
        )
        .expect("literal source is valid");
        assert_eq!(findings, []);
        assert!(scratch.observations.is_empty());
        assert!(scratch.word_tally.take_counts().is_empty());
        SourceChecker {
            checker: &checker,
            config: &config,
            resolved: None,
            ignores: &ignores,
            vocabulary: None,
            fuse_observations: true,
        }
        .check(
            Some(Utf8Path::new("source.txt")),
            Language::PlainText,
            "the the",
            &mut scratch,
            &mut findings,
        )
        .expect("literal source is valid");
        assert_eq!(
            scratch.observations.iter().map(|observation| observation.span).collect::<Vec<_>>(),
            [Span::new(0, 3), Span::new(4, 7)]
        );
        let vocabulary = Vocabulary::from_counts(scratch.word_tally.take_counts());
        assert_eq!(vocabulary.count("the"), 2);
        SourceChecker {
            checker: &checker,
            config: &config,
            resolved: None,
            ignores: &ignores,
            vocabulary: None,
            fuse_observations: true,
        }
        .check(
            Some(Utf8Path::new("source.txt")),
            Language::PlainText,
            "the",
            &mut scratch,
            &mut findings,
        )
        .expect("literal source is valid");
        assert_eq!(
            scratch.observations.iter().map(|observation| observation.span).collect::<Vec<_>>(),
            [Span::new(0, 3)]
        );
    }

    #[test]
    fn regression_malformed_selected_view_is_a_returned_file_error() {
        use super::SourceChecker;
        use crate::config::raw::RawView;
        use crate::patterns;
        use crate::views::ViewRule;

        let config = Config {
            views: vec![
                ViewRule::compile(&RawView {
                    paths: vec![String::from("*.json")],
                    format: Some(String::from("json")),
                    select: Vec::new(),
                })
                .expect("JSON view is valid"),
            ],
            ..Config::default()
        };
        let checker = checker();
        let ignores = patterns::Ignores::compile(&[]).expect("empty patterns are valid");
        let error = SourceChecker {
            checker: &checker,
            config: &config,
            resolved: None,
            ignores: &ignores,
            vocabulary: None,
            fuse_observations: false,
        }
        .check(
            Some(Utf8Path::new("broken.json")),
            Language::Json,
            "{",
            &mut WorkerScratch::default(),
            &mut Vec::new(),
        )
        .expect_err("selected JSON is malformed");
        assert_ne!(error, "");
    }

    /// A profile that refuses every file, standing in for settings that cannot be resolved.
    struct Unsettled;

    impl Profile for Unsettled {
        fn for_path(&self, _path: &Utf8Path) -> Result<Arc<Resolved>, Error> {
            Err(Error::Setting {
                key: String::from("dictionary.language"),
                detail: String::from("at least one language is required"),
            })
        }

        #[cfg_attr(coverage_nightly, coverage(off))]
        fn cache_root(&self) -> Option<&Utf8Path> {
            None
        }
    }

    struct CachedProfile {
        root: Utf8PathBuf,
        fixed: Fixed,
    }

    impl Profile for CachedProfile {
        fn for_path(&self, path: &Utf8Path) -> Result<Arc<Resolved>, Error> {
            self.fixed.for_path(path)
        }

        fn cache_root(&self) -> Option<&Utf8Path> {
            Some(&self.root)
        }
    }

    const AFF: &str = "SET UTF-8\n";
    const DIC: &str = "8\nthe\nquick\nbrown\nfox\nword\nspelled\ncatalog\ncatalogue\n";

    fn fixed() -> Fixed {
        Fixed::new(Config::default(), checker())
    }

    fn checker() -> WordChecker {
        let dictionary = Dictionary::new(AFF, DIC).expect("the fixture dictionary loads");

        WordChecker::new(dictionary, Policy::new())
    }

    fn words(findings: &[Finding]) -> Vec<&str> {
        findings.iter().map(Finding::word).collect()
    }

    fn check(config: &Config, language: Language, source: &str) -> Vec<Finding> {
        let mut findings = Vec::new();

        check_source(&checker(), config, language, source, &mut findings).expect("test configuration is valid");

        findings
    }

    /// A file written into a temporary tree, checked as it is found there.
    fn checked(name: &str, source: &str, config: &Config) -> (TempDir, Vec<Finding>) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join(name);

        fs::write(&path, source).expect("a written file");

        let (_source, findings) = check_file(&checker(), config, &path, None).expect("a readable file");

        (guard, findings)
    }

    #[test]
    fn a_broken_link_in_a_markdown_file_is_reported_beside_the_misspellings() {
        let source = "# the quick fox\n\nthe qiuck [word](docs/MANUAL.md) fox\n";
        let (_guard, findings) = checked("README.md", source, &Config::default());

        // In the order they appear in the file, misspelling and link together, because a reader
        // works down the file rather than down a list of categories.
        assert_eq!(words(&findings), vec!["qiuck", "docs/MANUAL.md"]);
    }

    #[test]
    fn a_link_is_left_alone_when_the_setting_is_off_and_when_the_file_is_not_markdown() {
        let source = "the [word](docs/MANUAL.md) fox\n";

        let config = Config {
            markdown_links: false,
            ..Config::default()
        };

        let (_guard, findings) = checked("README.md", source, &config);
        assert!(findings.is_empty(), "{:?}", words(&findings));

        let (_guard, findings) = checked("notes.txt", source, &Config::default());
        assert!(findings.is_empty(), "{:?}", words(&findings));
    }

    #[test]
    fn a_directive_withdraws_a_broken_link_as_it_withdraws_a_misspelling() {
        let source = "<!-- spellotron:ignore-next-line -->\nthe [word](docs/MANUAL.md) fox\n";
        let (_guard, findings) = checked("README.md", source, &Config::default());

        assert!(findings.is_empty(), "{:?}", words(&findings));
    }

    #[test]
    fn a_misspelling_in_a_comment_is_found() {
        let findings = check(&Config::default(), Language::Rust, "// the qiuck fox\n");

        assert_eq!(words(&findings), vec!["qiuck"]);
    }

    #[test]
    fn code_outside_the_comments_is_not_checked() {
        // The whole point of extracting first: identifiers are not prose and reporting them would
        // bury every real finding.
        let findings = check(&Config::default(), Language::Rust, "fn zzblx() { let qwrt = 1; }\n");

        assert!(findings.is_empty(), "{:?}", words(&findings));
    }

    #[test]
    fn string_literals_are_left_alone_unless_asked_for() {
        let source = r#"fn f() { let s = "the qiuck fox"; }"#;

        let findings = check(&Config::default(), Language::Rust, source);
        assert!(findings.is_empty(), "{:?}", words(&findings));

        let config = Config {
            segments: vec![SegmentKind::StringLiteral],
            ..Config::default()
        };
        let findings = check(&config, Language::Rust, source);
        assert_eq!(words(&findings), vec!["qiuck"]);
    }

    #[test]
    fn findings_point_at_the_word_in_the_original_file() {
        // Offsets survive extraction: they index the file, not the extracted segment.
        let source = "fn main() {}\n// the qiuck fox\n";

        let findings = check(&Config::default(), Language::Rust, source);

        let span = findings.first().expect("one finding").span();
        assert_eq!(span.slice(source), Some("qiuck"));
    }

    #[test]
    fn a_finding_remembers_which_kind_of_text_it_came_from() {
        let config = Config {
            segments: vec![SegmentKind::Comment, SegmentKind::DocComment],
            ..Config::default()
        };

        let findings = check(&config, Language::Rust, "/// the qiuck fox\nfn f() {}\n");

        assert_eq!(findings.first().expect("one finding").kind(), SegmentKind::DocComment);
    }

    #[test]
    fn a_markdown_file_is_checked_throughout() {
        let findings = check(&Config::default(), Language::Markdown, "The qiuck brown fox.\n");

        assert_eq!(words(&findings), vec!["qiuck"]);
    }

    #[test]
    fn several_misspellings_come_back_in_the_order_they_appear() {
        let findings = check(&Config::default(), Language::Rust, "// the qiuck brwon fox\n");

        assert_eq!(words(&findings), vec!["qiuck", "brwon"]);
    }

    #[test]
    fn a_directive_withdraws_a_finding_on_its_own_line() {
        let findings = check(&Config::default(), Language::Rust, "// the qiuck fox spellotron:ignore\n");

        assert!(findings.is_empty(), "{:?}", words(&findings));
    }

    #[test]
    fn a_directive_leaves_the_lines_it_does_not_cover_alone() {
        let source = "// the qiuck fox spellotron:ignore\n// the brwon fox\n";

        let findings = check(&Config::default(), Language::Rust, source);

        assert_eq!(words(&findings), vec!["brwon"]);
    }

    #[test]
    fn a_next_line_directive_reaches_the_comment_below_it() {
        let source = "// spellotron:ignore-next-line\n// the qiuck fox\n";

        let findings = check(&Config::default(), Language::Rust, source);

        assert!(findings.is_empty(), "{:?}", words(&findings));
    }

    #[test]
    fn a_directive_naming_a_word_still_reports_the_others() {
        let source = "// the qiuck brwon fox spellotron:ignore qiuck\n";

        let findings = check(&Config::default(), Language::Rust, source);

        assert_eq!(words(&findings), vec!["brwon"]);
    }

    #[test]
    fn a_region_directive_covers_the_comments_between_its_ends() {
        let source = "// spellotron:ignore-start\n// the qiuck fox\n// spellotron:ignore-end\n// the brwon fox\n";

        let findings = check(&Config::default(), Language::Rust, source);

        assert_eq!(words(&findings), vec!["brwon"]);
    }

    #[test]
    fn a_directive_works_in_a_language_other_than_rust() {
        let source = "# the qiuck fox spellotron:ignore\n# the brwon fox\n";

        let findings = check(&Config::default(), Language::Python, source);

        assert_eq!(words(&findings), vec!["brwon"]);
    }

    #[test]
    fn a_directive_works_in_markdown_where_every_line_is_prose() {
        let source = "The qiuck fox. <!-- spellotron:ignore -->\n\nThe brwon fox.\n";

        let findings = check(&Config::default(), Language::Markdown, source);

        assert_eq!(words(&findings), vec!["brwon"]);
    }

    #[test]
    fn a_file_is_read_and_checked_from_disk() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("lib.rs");
        fs::write(&path, "// the qiuck fox\n").expect("written");

        let (source, findings) = check_file(&checker(), &Config::default(), &path, None).expect("read");

        assert_eq!(source, "// the qiuck fox\n");
        assert_eq!(words(&findings), vec!["qiuck"]);
    }

    #[test]
    fn unchanged_file_findings_round_trip_through_the_persistent_cache() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("lib.rs");
        fs::write(&path, "// the qiuck fox\n").expect("written");
        let profile = fixed();
        let resolved = profile.for_path(&path).expect("resolved");
        let cache = FindingsCache::in_directory(root.join("cache"));
        let context = CacheContext {
            root: &root,
            cache: &cache,
        };
        let mut scratch = WorkerScratch::default();

        let first = check_resolved_file_with(&resolved, &path, None, &mut scratch, Some(context)).expect("cold check");
        let second = check_resolved_file_with(&resolved, &path, None, &mut scratch, Some(context)).expect("cached check");
        let stats = cache.stats();

        assert_eq!(first, second);
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.writes, 1);
        assert_eq!(stats.hits, 1);
    }

    #[test]
    fn a_full_cache_hit_answers_the_contents_and_the_name_without_building_a_checker() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("qiuck.rs");
        fs::write(&path, "// the wrold fox\n").expect("written");
        let raw: crate::config::RawConfig =
            toml::from_str("[options]\nscope = [\"comment\", \"filename\"]\n").expect("the fixture configuration parses");
        let mut layers = crate::config::Layers::new();
        layers.push(crate::config::Source::Project(root.join("spellotron.toml")), raw);
        let cache = FindingsCache::in_directory(root.join("cache"));
        let context = CacheContext {
            root: &root,
            cache: &cache,
        };
        let check = |name: Option<&mut NameFindings>| {
            let profile = crate::profile::Layered::new(&layers, root.clone()).expect("profile");
            let resolved = profile.for_path(&path).expect("resolved");
            let (_source, findings) = check_resolved_file_with_fused(
                &resolved,
                &path,
                MAX_FILE_BYTES,
                None,
                &mut WorkerScratch::default(),
                Some(context),
                false,
                name,
            )
            .expect("checked");
            (resolved.is_built(), words(&findings).join(" "))
        };

        let mut warm = None;
        let (cold_built, cold_words) = check(None);
        let (warm_built, warm_words) = check(Some(&mut warm));

        assert!(cold_built);
        assert!(!warm_built);
        assert_eq!(cold_words, "wrold");
        assert_eq!(warm_words, cold_words);
        let (name, names) = warm.expect("the cold check stored the name findings although nobody asked for them");
        assert_eq!(name, "qiuck.rs");
        assert_eq!(words(&names), ["qiuck"]);
        assert_eq!(cache.stats().hits, 1);
    }

    #[test]
    fn cache_revalidation_distinguishes_changes_and_errors() {
        let path = Utf8Path::new("src/lib.rs");
        let mut warnings = Vec::new();

        assert!(cache_key_matches(Ok(String::from("expected")), "expected", path, &mut warnings));
        assert!(!cache_key_matches(Ok(String::from("changed")), "expected", path, &mut warnings));
        assert_eq!(warnings, Vec::<String>::new());
        assert!(!cache_key_matches(
            Err(io::Error::other("after failure")),
            "expected",
            path,
            &mut warnings
        ));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("result was not cached"));
    }

    #[test]
    fn an_initial_cache_fingerprint_error_falls_back_to_checking() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("lib.rs");
        fs::write(&path, "// the qiuck fox\n").expect("written");
        let profile = fixed();
        let resolved = profile.for_path(&path).expect("resolved");
        let cache = FindingsCache::in_directory(root.join("cache"));
        let context = CacheContext {
            root: &root,
            cache: &cache,
        };
        let mut scratch = WorkerScratch::default();

        let (_source, findings) = check_resolved_file_with_key(
            &resolved,
            &path,
            MAX_FILE_BYTES,
            None,
            &mut scratch,
            Some(context),
            &mut |_base, _remembered| Err(io::Error::other("fingerprint failed")),
            false,
            None,
        )
        .expect("checked");

        assert_eq!(words(&findings), ["qiuck"]);
        assert!(scratch.cache_warnings[0].contains("fingerprint failed"));
    }

    #[test]
    fn a_run_keys_documents_by_link_targets_as_it_first_saw_them() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("README.md");
        let target = root.join("target.md");
        fs::write(&path, "[the qiuck fox](target.md#title)\n").expect("written");
        fs::write(&target, "# Title\n").expect("written");
        let profile = fixed();
        let resolved = profile.for_path(&path).expect("resolved");
        let check = |cache: &FindingsCache| {
            let context = CacheContext { root: &root, cache };
            let (_source, findings) =
                check_resolved_file_with(&resolved, &path, None, &mut WorkerScratch::default(), Some(context)).expect("checked");
            findings.len()
        };
        let run = FindingsCache::in_directory(root.join("cache"));

        assert_eq!(check(&run), 1);
        fs::write(&target, "# Renamed\n").expect("written");
        assert_eq!(check(&run), 1, "the run answers from the target as it first saw it");
        let stats = run.stats();
        assert_eq!((stats.misses, stats.writes, stats.hits), (1, 1, 1));

        let next = FindingsCache::in_directory(root.join("cache"));
        assert_eq!(check(&next), 2, "the next run sees the edited target and the broken anchor");
        assert_eq!(next.stats().hits, 0);
    }

    #[test]
    fn a_changed_cache_key_prevents_a_new_result_from_being_stored() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("lib.rs");
        let source = "// the qiuck fox\n";
        fs::write(&path, source).expect("written");
        let profile = fixed();
        let resolved = profile.for_path(&path).expect("resolved");
        let actual = findings_cache::key(&root, &resolved, &path, source, Language::Rust, None).expect("key");
        let cache = FindingsCache::in_directory(root.join("cache"));
        let context = CacheContext {
            root: &root,
            cache: &cache,
        };
        let mut scratch = WorkerScratch::default();
        let mut calls = 0;

        let (_source, findings) = check_resolved_file_with_key(
            &resolved,
            &path,
            MAX_FILE_BYTES,
            None,
            &mut scratch,
            Some(context),
            &mut |_base, remembered| {
                calls += 1;
                Ok(if remembered.is_some() {
                    actual.clone()
                } else {
                    String::from("changed")
                })
            },
            false,
            None,
        )
        .expect("checked");

        assert_eq!(words(&findings), ["qiuck"]);
        assert_eq!(calls, 2);
        assert_eq!(cache.stats().writes, 0);
    }

    #[test]
    fn cache_corruption_and_io_failures_fall_back_to_normal_checking() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("lib.rs");
        let source = "// the qiuck fox\n";
        fs::write(&path, source).expect("written");
        let profile = fixed();
        let resolved = profile.for_path(&path).expect("resolved");
        let key = findings_cache::key(&root, &resolved, &path, source, Language::Rust, None).expect("cache key");

        let cache_directory = root.join("cache");
        fs::create_dir_all(cache_directory.join("shard")).expect("cache shard");
        fs::write(cache_directory.join("shard").join(format!("{key}.json")), b"not JSON").expect("corrupt entry");
        let cache = FindingsCache::in_directory(cache_directory.clone());
        let context = CacheContext {
            root: &root,
            cache: &cache,
        };
        let mut scratch = WorkerScratch::default();

        let (_source, findings) = check_resolved_file_with(&resolved, &path, None, &mut scratch, Some(context)).expect("checked");
        assert_eq!(words(&findings), ["qiuck"]);
        assert!(scratch.cache_warnings.iter().any(|warning| warning.contains("removed corrupt")));

        fs::remove_dir_all(&cache_directory).expect("cache removed");
        fs::write(&cache_directory, b"not a directory").expect("blocked cache");
        scratch.cache_warnings.clear();
        let blocked_cache = FindingsCache::in_directory(cache_directory);
        let blocked_context = CacheContext {
            root: &root,
            cache: &blocked_cache,
        };

        let (_source, findings) = check_resolved_file_with(&resolved, &path, None, &mut scratch, Some(blocked_context)).expect("checked");
        assert_eq!(words(&findings), ["qiuck"]);
        assert!(scratch.cache_warnings.iter().any(|warning| warning.contains("could not read")));
        assert!(scratch.cache_warnings.iter().any(|warning| warning.contains("could not write")));
    }

    #[test]
    fn an_invalid_link_target_is_reported_without_failing_the_document() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("README.md");
        fs::write(&path, "[word](bad%00.md)\n").expect("written");
        let profile = fixed();
        let resolved = profile.for_path(&path).expect("resolved");
        let cache = FindingsCache::in_directory(root.join("cache"));
        let context = CacheContext {
            root: &root,
            cache: &cache,
        };
        let mut scratch = WorkerScratch::default();

        let (_source, findings) =
            check_resolved_file_with(&resolved, &path, None, &mut scratch, Some(context)).expect("the target error stays local");

        assert_eq!(findings.len(), 1);
        assert!(scratch.cache_warnings.is_empty(), "{:?}", scratch.cache_warnings);
    }

    #[test]
    fn a_reader_that_grows_beyond_the_limit_is_rejected() {
        const TEST_LIMIT: u64 = 1024;
        assert_eq!(MAX_FILE_BYTES, 256 * 1024 * 1024);
        let bytes = vec![b'x'; usize::try_from(TEST_LIMIT).expect("limit fits") + 1];

        let error = read_source_with_limit(&mut Cursor::new(bytes), &mut Vec::new(), TEST_LIMIT).expect_err("reader grew");

        assert!(error.contains("grew beyond"), "{error}");
        let error = super::read_source_with(&mut Cursor::new(b"abcd"), 3, 3).expect_err("four bytes exceed a three-byte limit");
        assert!(error.contains("grew beyond 3 bytes"), "{error}");
    }

    #[test]
    fn a_file_that_is_not_utf8_is_a_failure_rather_than_a_panic() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("binary.rs");
        fs::write(&path, [0xff_u8, 0xfe, 0x00]).expect("written");

        let _ignored = check_file(&checker(), &Config::default(), &path, None).expect_err("the file does not exist");
    }

    #[test]
    fn invalid_file_skip_patterns_are_reported() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("source.rs");
        fs::write(&path, "// the qiuck fox\n").expect("written");
        let config = Config {
            skip_patterns: vec![String::from("[")],
            ..Config::default()
        };

        let error = check_file(&checker(), &config, &path, None).expect_err("pattern is invalid");

        assert!(error.contains("regex"), "{error}");
    }

    #[test]
    fn invalid_resolved_skip_patterns_are_reported() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("source.rs");
        fs::write(&path, "// the qiuck fox\n").expect("written");
        let profile = Fixed::new(
            Config {
                skip_patterns: vec![String::from("[")],
                ..Config::default()
            },
            checker(),
        );
        let resolved = profile.for_path(&path).expect("resolved");

        let error = check_resolved_file_with(&resolved, &path, None, &mut WorkerScratch::default(), None).expect_err("pattern is invalid");

        assert!(error.contains("regex"), "{error}");
    }

    #[test]
    fn a_run_reports_every_file_and_totals_them() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let good = root.join("good.rs");
        let bad = root.join("bad.rs");
        fs::write(&good, "// the quick brown fox\n").expect("written");
        fs::write(&bad, "// the qiuck brwon fox\n").expect("written");

        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute(&mut host, &mut reporter, &fixed(), &[bad, good], 0, &Filters::default()).expect("the host accepts writes");

        assert_eq!(summary.files_checked, 2);
        assert_eq!(summary.files_with_findings, 1);
        assert_eq!(summary.findings, 2);
        assert!(host.output().contains("qiuck"), "{}", host.output());
    }

    #[test]
    fn an_unavailable_cache_is_reported_and_checking_continues() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("lib.rs");
        fs::write(&path, "// the qiuck fox\n").expect("written");
        let profile = CachedProfile { root, fixed: fixed() };
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute_with_cache(&mut host, &mut reporter, &profile, &[path], 1, &Filters::default(), &mut |_root| {
            Some(Err(io::Error::new(io::ErrorKind::PermissionDenied, "cache denied")))
        })
        .expect("checking continues");

        assert_eq!(summary.files_checked, 1);
        assert_eq!(summary.findings, 1);
        assert!(host.output().contains("qiuck"));
        assert!(host.errors().contains("persistent findings cache is unavailable"));
        assert!(host.errors().contains("cache denied"));
    }

    #[test]
    fn an_unavailable_cache_error_is_propagated_when_stderr_is_closed() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let profile = CachedProfile { root, fixed: fixed() };
        let mut host = BrokenHost::with_broken_errors();
        let mut reporter = TextReporter::new();

        let error = execute_with_cache(&mut host, &mut reporter, &profile, &[], 1, &Filters::default(), &mut |_root| {
            Some(Err(io::Error::new(io::ErrorKind::PermissionDenied, "cache denied")))
        })
        .expect_err("stderr is closed");

        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn a_cache_that_cannot_be_finished_is_reported_and_checking_continues() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("lib.rs");
        fs::write(&path, "// the qiuck fox\n").expect("written");
        let directory = root.join("cache");
        fs::create_dir_all(directory.join("state")).expect("a directory where the cache state belongs");
        let profile = CachedProfile { root, fixed: fixed() };
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute_with_cache(&mut host, &mut reporter, &profile, &[path], 1, &Filters::default(), &mut |_root| {
            Some(Ok(FindingsCache::in_directory(directory.clone())))
        })
        .expect("checking continues");

        assert_eq!(summary.files_checked, 1);
        assert_eq!(summary.findings, 1);
        assert!(host.output().contains("qiuck"));
        assert!(host.errors().contains("could not update the findings cache"), "{}", host.errors());
    }

    #[test]
    fn a_cache_finish_error_is_propagated_when_stderr_is_closed() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("lib.rs");
        fs::write(&path, "// the qiuck fox\n").expect("written");
        let directory = root.join("cache");
        fs::create_dir_all(directory.join("state")).expect("a directory where the cache state belongs");
        let profile = CachedProfile { root, fixed: fixed() };
        let mut host = BrokenHost::with_broken_errors();
        let mut reporter = TextReporter::new();

        let error = execute_with_cache(&mut host, &mut reporter, &profile, &[path], 1, &Filters::default(), &mut |_root| {
            Some(Ok(FindingsCache::in_directory(directory.clone())))
        })
        .expect_err("stderr is closed");

        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn a_cache_directory_that_is_not_utf8_is_reported_and_checking_continues() {
        #[cfg(unix)]
        let directory = {
            use std::os::unix::ffi::OsStrExt as _;
            std::path::PathBuf::from(std::ffi::OsStr::from_bytes(b"cache-\xff"))
        };
        #[cfg(windows)]
        let directory = {
            use std::os::windows::ffi::OsStringExt as _;
            std::path::PathBuf::from(std::ffi::OsString::from_wide(&[0x63, 0xD800]))
        };
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("lib.rs");
        fs::write(&path, "// the qiuck fox\n").expect("written");
        let profile = CachedProfile { root, fixed: fixed() };
        let mut host = BufferHost::new().with_cache_directory(directory);

        let summary = execute(&mut host, &mut TextReporter::new(), &profile, &[path], 1, &Filters::default()).expect("checking continues");

        assert_eq!(summary.findings, 1);
        assert!(
            host.errors().contains("persistent findings cache is unavailable"),
            "{}",
            host.errors()
        );
        assert!(host.errors().contains("is not UTF-8"), "{}", host.errors());
    }

    #[test]
    fn a_run_keeps_findings_only_in_the_cache_directory_its_host_chooses() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().join("project")).expect("UTF-8");
        fs::create_dir(&root).expect("project");
        let path = root.join("lib.rs");
        fs::write(&path, "// the qiuck fox\n").expect("written");
        let profile = CachedProfile {
            root: root.clone(),
            fixed: fixed(),
        };
        let directory = guard.path().join("cache");

        execute(
            &mut BufferHost::new(),
            &mut TextReporter::new(),
            &profile,
            from_ref(&path),
            1,
            &Filters::default(),
        )
        .expect("checked");
        assert!(!directory.exists());

        let mut host = BufferHost::new().with_cache_directory(&directory);
        execute(
            &mut host,
            &mut TextReporter::new(),
            &profile,
            from_ref(&path),
            1,
            &Filters::default(),
        )
        .expect("checked");

        let opened = FindingsCache::open(&Utf8PathBuf::from_path_buf(directory).expect("UTF-8"), &root);
        let key = findings_cache::key(
            &root,
            &profile.for_path(&path).expect("resolved"),
            &path,
            "// the qiuck fox\n",
            Language::Rust,
            None,
        )
        .expect("key");
        assert!(matches!(opened.get(&key).expect("read"), Lookup::Hit(findings) if words(&findings) == ["qiuck"]));
    }
    #[test]
    fn report_checked_emits_cache_warnings_before_a_file_failure() {
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();
        let mut summary = Summary::default();

        report_checked(
            &mut host,
            &mut reporter,
            &Filters::default(),
            &mut summary,
            Utf8Path::new("broken.rs"),
            Checked {
                name: None,
                contents: Err(String::from("not readable")),
                warnings: vec![String::from("cache warning")],
                word_counts: None,
                observed: None,
            },
        )
        .expect("reported");

        assert!(host.errors().contains("spellotron: cache warning"));
        assert!(host.errors().contains("not readable"));
        assert_eq!(summary.files_failed, 1);
    }

    #[test]
    fn a_closed_error_stream_while_reporting_a_warning_is_returned() {
        let mut host = BrokenHost::with_broken_errors();
        let mut reporter = TextReporter::new();
        let mut summary = Summary::default();

        let error = report_checked(
            &mut host,
            &mut reporter,
            &Filters::default(),
            &mut summary,
            Utf8Path::new("warned.rs"),
            Checked {
                name: None,
                contents: Ok((String::new(), Vec::new())),
                warnings: vec![String::from("cache warning")],
                word_counts: None,
                observed: None,
            },
        )
        .expect_err("stderr is closed");

        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn a_file_whose_settings_do_not_resolve_has_no_name_findings() {
        let context = FileCheckContext {
            profile: &Unsettled,
            vocabulary: None,
            cache: None,
            tally_words: false,
        };

        let checked = super::check_one(
            context,
            Utf8Path::new("unsettled.rs"),
            MAX_FILE_BYTES,
            &mut WorkerScratch::default(),
        );

        assert!(checked.name.is_none());
        assert_eq!(
            checked.contents.expect_err("settings do not resolve"),
            "the setting `dictionary.language` cannot be used: at least one language is required"
        );
    }

    #[test]
    fn a_filename_finding_propagates_reporter_output_failure() {
        let mut host = BrokenHost::after(0);
        let mut reporter = TextReporter::new();
        let mut summary = Summary::default();
        let findings = vec![Finding::spelling(
            SegmentKind::FileName,
            Misspelling::new("mispelled", Span::new(0, 9), &[]),
        )];

        let error = report_checked(
            &mut host,
            &mut reporter,
            &Filters::default(),
            &mut summary,
            Utf8Path::new("mispelled.rs"),
            Checked {
                name: Some((String::from("mispelled.rs"), findings)),
                contents: Ok((String::new(), Vec::new())),
                warnings: Vec::new(),
                word_counts: None,
                observed: None,
            },
        )
        .expect_err("output is closed");

        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    /// A tree of one file, checked with `settings` in force and the words counted first.
    fn checked_with_counts(source: &str, settings: &Config) -> (TempDir, String, Summary) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("terms.md");

        fs::write(&path, source).expect("written");

        let files = [path];
        let profile = Fixed::new(settings.clone(), checker());
        let vocabulary = Vocabulary::collect(&profile, &files, 1, settings);

        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let filters = Filters {
            vocabulary: Some(&vocabulary),
            ..Filters::default()
        };

        let summary = execute(&mut host, &mut reporter, &profile, &files, 1, &filters).expect("the host accepts writes");

        (guard, host.output().to_owned(), summary)
    }

    fn spelling_two_ways() -> Config {
        Config {
            report_english_variants: true,
            ..Config::default()
        }
    }

    #[test]
    fn a_word_the_tree_spells_two_ways_is_reported_as_the_spelling_it_uses_less() {
        let (_guard, output, summary) = checked_with_counts(
            "The catalog the catalog the catalog the catalog.\n\nThe catalogue.\n",
            &spelling_two_ways(),
        );

        assert_eq!(summary.findings, 1, "{output}");
        assert!(
            output.contains("variant: `catalogue` is one of two spellings this project uses"),
            "{output}"
        );
        assert!(output.contains("the project writes `catalog` 4 times, first at"), "{output}");
    }

    #[test]
    fn a_tree_that_spells_every_word_one_way_is_left_alone() {
        let (_guard, output, summary) = checked_with_counts("The catalog the catalog.\n", &spelling_two_ways());

        assert_eq!(summary.findings, 0, "{output}");
    }

    #[test]
    fn a_pair_the_dictionary_does_not_know_both_halves_of_is_not_a_variant() {
        // `catalogues` and `catalogs` reduce to one key, but neither is a word here, so the pair is
        // the rules' invention rather than the project's drift.
        let (_guard, output, _summary) = checked_with_counts("The catalogs the catalogs the catalogues.\n", &spelling_two_ways());

        assert!(!output.contains("variant:"), "{output}");
    }

    #[test]
    fn a_variant_the_file_suppresses_is_not_reported() {
        let (_guard, output, summary) = checked_with_counts(
            "The catalog the catalog the catalog the catalog.\n\nThe catalogue. <!-- spellotron:ignore catalogue -->\n",
            &spelling_two_ways(),
        );

        assert_eq!(summary.findings, 0, "{output}");
    }

    #[test]
    fn a_variant_inside_an_ignored_pattern_is_not_reported() {
        let settings = Config {
            skip_patterns: vec![String::from("The catalogue")],
            ..spelling_two_ways()
        };

        let (_guard, output, summary) =
            checked_with_counts("The catalog the catalog the catalog the catalog.\n\nThe catalogue.\n", &settings);

        assert_eq!(summary.findings, 0, "{output}");
    }

    #[test]
    fn the_shared_variant_pass_keeps_allowed_words_visible() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("terms.md");
        fs::write(&path, "The catalog the catalog the catalog the catalog.\nThe catalogue.\n").expect("written");
        let settings = spelling_two_ways();
        let mut allowed = WordList::new();
        allowed.insert("catalogue").expect("allowed word");
        let checker = WordChecker::new(
            Dictionary::new(AFF, "7\nthe\nquick\nbrown\nfox\nword\nspelled\ncatalog\n").expect("dictionary"),
            Policy::builder().allowed_words(allowed).build(),
        );
        let profile = Fixed::new(settings.clone(), checker);
        let files = [path];
        let vocabulary = Vocabulary::collect(&profile, &files, 1, &settings);
        let filters = Filters {
            vocabulary: Some(&vocabulary),
            ..Filters::default()
        };
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute(&mut host, &mut reporter, &profile, &files, 1, &filters).expect("checked");

        assert_eq!(summary.findings, 1, "{}", host.output());
        assert!(host.output().contains("variant: `catalogue`"), "{}", host.output());
    }

    #[test]
    fn an_unreadable_file_does_not_stop_the_run() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let broken = root.join("broken.rs");
        let good = root.join("good.rs");
        fs::write(&broken, [0xff_u8, 0xfe, 0x00]).expect("written");
        fs::write(&good, "// the qiuck fox\n").expect("written");

        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary =
            execute(&mut host, &mut reporter, &fixed(), &[broken, good], 0, &Filters::default()).expect("the host accepts writes");

        assert_eq!(summary.files_checked, 2, "each requested file has one final outcome");
        assert_eq!(summary.files_failed, 1);
        assert_eq!(summary.findings, 1, "the readable file was still checked");
        assert!(host.errors().contains("broken.rs"), "{}", host.errors());
    }

    /// A tree of `count` files, each with one misspelling, named so that path order is obvious.
    fn tree(root: &Utf8PathBuf, count: usize) -> Vec<Utf8PathBuf> {
        (0..count)
            .map(|index| {
                let path = root.join(format!("file{index:04}.rs"));
                fs::write(&path, "// the qiuck brown fox\n").expect("written");
                path
            })
            .collect()
    }

    /// The file names named in the reporter's output, in the order it named them.
    fn reported_order(output: &str) -> Vec<&str> {
        output
            .lines()
            .filter_map(|line| line.strip_prefix(" --> "))
            .filter_map(|line| line.rsplit(['/', '\\']).next().filter(|name| name.starts_with("file")))
            .map(|name| name.split(':').next().unwrap_or(name))
            .collect()
    }

    fn run_over(files: &[Utf8PathBuf], jobs: usize) -> (Summary, String) {
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute(&mut host, &mut reporter, &fixed(), files, jobs, &Filters::default()).expect("the host accepts writes");

        (summary, host.output().to_owned())
    }

    #[test]
    fn every_file_is_checked_however_many_threads_there_are() {
        // More files than one batch holds, so that nothing is lost at a batch boundary — the seam
        // a chunked parallel run introduces and a sequential one does not have.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let files = tree(&root, 200);

        for jobs in [1, 2, 8] {
            let (summary, _output) = run_over(&files, jobs);

            assert_eq!(summary.files_checked, 200, "with {jobs} threads");
            assert_eq!(summary.findings, 200, "with {jobs} threads");
        }
    }

    #[test]
    fn findings_are_reported_in_path_order_whatever_the_thread_count() {
        // The property that makes a parallel run usable: its output can be diffed, compared
        // between machines, and asserted on. Left to the scheduler it would differ every run.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let files = tree(&root, 200);

        let (_summary, sequential) = run_over(&files, 1);
        let expected = reported_order(&sequential);

        assert_eq!(expected.len(), 200, "the fixture is meant to report every file");

        for attempt in 0..4 {
            let (_summary, parallel) = run_over(&files, 8);

            assert_eq!(reported_order(&parallel), expected, "attempt {attempt}");
        }
    }

    #[test]
    fn one_bounded_worker_set_is_reused_across_every_batch() {
        struct CountingProfile {
            fixed: Fixed,
            threads: Arc<Mutex<HashSet<ThreadId>>>,
            started: Arc<Barrier>,
        }

        impl Profile for CountingProfile {
            fn for_path(&self, path: &Utf8Path) -> Result<Arc<Resolved>, Error> {
                let mut threads = self.threads.lock().unwrap_or_else(PoisonError::into_inner);
                let first_call = threads.insert(thread::current().id());
                drop(threads);
                if first_call {
                    let _wait = self.started.wait();
                }
                self.fixed.for_path(path)
            }

            #[cfg_attr(coverage_nightly, coverage(off))]
            fn cache_root(&self) -> Option<&Utf8Path> {
                None
            }
        }

        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let files = tree(&root, 200);
        let threads = Arc::new(Mutex::new(HashSet::new()));
        let profile = CountingProfile {
            fixed: fixed(),
            threads: Arc::clone(&threads),
            started: Arc::new(Barrier::new(4)),
        };
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute(&mut host, &mut reporter, &profile, &files, 4, &Filters::default()).expect("checked");

        assert_eq!(summary.files_checked, files.len());
        assert_eq!(threads.lock().expect("counter lock").len(), 4);
    }

    #[test]
    fn requests_above_the_production_job_limit_create_no_more_workers() {
        struct CountingProfile {
            fixed: Fixed,
            threads: Arc<Mutex<HashSet<ThreadId>>>,
            started: Arc<Barrier>,
        }

        impl Profile for CountingProfile {
            fn for_path(&self, path: &Utf8Path) -> Result<Arc<Resolved>, Error> {
                let mut threads = self.threads.lock().unwrap_or_else(PoisonError::into_inner);
                let first_call = threads.insert(thread::current().id());
                drop(threads);
                if first_call {
                    let _wait = self.started.wait();
                }
                self.fixed.for_path(path)
            }

            #[cfg_attr(coverage_nightly, coverage(off))]
            fn cache_root(&self) -> Option<&Utf8Path> {
                None
            }
        }

        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let files = tree(&root, MAX_JOBS + 1);
        let threads = Arc::new(Mutex::new(HashSet::new()));
        let profile = CountingProfile {
            fixed: fixed(),
            threads: Arc::clone(&threads),
            started: Arc::new(Barrier::new(MAX_JOBS)),
        };
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute(&mut host, &mut reporter, &profile, &files, MAX_JOBS + 1, &Filters::default()).expect("checked");

        assert_eq!(summary.files_checked, files.len());
        assert_eq!(threads.lock().expect("counter lock").len(), MAX_JOBS);
    }

    #[test]
    fn parallel_results_are_reported_in_path_order_when_they_finish_out_of_order() {
        // The first file's check waits until the third is requested. With two workers the other
        // one has then already sent the second file's result, so results always arrive out of
        // path order and only the sort before reporting restores it.
        struct HoldsFirst {
            fixed: Fixed,
            first: Utf8PathBuf,
            last: Utf8PathBuf,
            last_requested: Arc<(Mutex<bool>, Condvar)>,
        }

        impl Profile for HoldsFirst {
            fn for_path(&self, path: &Utf8Path) -> Result<Arc<Resolved>, Error> {
                let (requested, changed) = &*self.last_requested;
                if path == self.last {
                    *requested.lock().unwrap_or_else(PoisonError::into_inner) = true;
                    changed.notify_all();
                } else if path == self.first {
                    let guard = requested.lock().unwrap_or_else(PoisonError::into_inner);
                    let _released = changed
                        .wait_while(guard, |requested| !*requested)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                self.fixed.for_path(path)
            }

            #[cfg_attr(coverage_nightly, coverage(off))]
            fn cache_root(&self) -> Option<&Utf8Path> {
                None
            }
        }

        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let files = tree(&root, 3);
        for filters in [Filters::default(), fused()] {
            let profile = HoldsFirst {
                fixed: fixed(),
                first: files[0].clone(),
                last: files[2].clone(),
                last_requested: Arc::new((Mutex::new(false), Condvar::new())),
            };
            let mut host = BufferHost::new();
            let mut reporter = TextReporter::new();

            let summary = execute(&mut host, &mut reporter, &profile, &files, 2, &filters).expect("checked");

            assert_eq!(summary.findings, 3, "{}", host.output());
            assert_eq!(
                reported_order(host.output()),
                ["file0000.rs", "file0001.rs", "file0002.rs"],
                "fused: {}",
                filters.fuse_variants
            );
        }
    }

    #[test]
    fn a_worker_stops_when_its_result_receiver_disconnects() {
        let profile = CountedProfile::new();
        let files = copies_of_the_project_source(2);
        let (tasks_tx, tasks_rx) = bounded(2);
        let (results_tx, results_rx) = bounded(2);
        drop(results_rx);
        for index in 0..2 {
            tasks_tx.send((index, MAX_FILE_BYTES)).expect("worker task");
        }
        drop(tasks_tx);

        check_worker(
            FileCheckContext {
                profile: &profile,
                vocabulary: None,
                cache: None,
                tally_words: false,
            },
            &files,
            &tasks_rx,
            &results_tx,
        );

        assert_eq!(profile.take_counts().0, 1, "the worker stops after its first undeliverable result");

        let (tasks_tx, tasks_rx) = bounded(2);
        let (results_tx, results_rx) = bounded(2);
        drop(results_rx);
        for index in 0..2 {
            tasks_tx
                .send((index, MAX_FILE_BYTES))
                .expect("the task receiver is still held here");
        }
        drop(tasks_tx);

        super::tally_worker(&profile, &files, &tasks_rx, &results_tx);

        assert_eq!(
            profile.take_counts().0,
            1,
            "a counting worker stops after its first undeliverable result"
        );
    }

    #[test]
    fn disconnected_worker_channels_report_which_side_stopped() {
        let (tasks_tx, tasks_rx) = bounded(1);
        drop(tasks_rx);
        let send_error = send_task(&tasks_tx, 0).expect_err("workers stopped");

        let (results_tx, results_rx) = bounded(1);
        drop(results_tx);
        let receive_error = receive_result(&results_rx).err().expect("workers stopped");

        assert!(send_error.to_string().contains("before the run completed"));
        assert!(receive_error.to_string().contains("before returning their results"));
    }

    #[test]
    #[expect(clippy::clone_on_copy, reason = "exercise the required Clone implementation behind Copy")]
    fn checking_contexts_clone_their_borrowed_state() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let cache = FindingsCache::in_directory(root.join("cache"));
        let cache_context = CacheContext {
            root: &root,
            cache: &cache,
        };
        let profile = fixed();
        let file_context = FileCheckContext {
            profile: &profile,
            vocabulary: None,
            cache: Some(cache_context),
            tally_words: false,
        };

        let cloned_cache = cache_context.clone();
        let cloned_file = file_context.clone();

        assert_eq!(cloned_cache.root, cache_context.root);
        assert_eq!(cloned_file.cache.map(|context| context.root), Some(root.as_path()));
    }

    #[test]
    fn an_unreadable_file_in_a_parallel_run_still_leaves_the_others_reported() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let mut files = tree(&root, 40);
        let broken = root.join("broken.rs");
        fs::write(&broken, [0xff_u8, 0xfe, 0x00]).expect("written");
        files.push(broken);

        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute(&mut host, &mut reporter, &fixed(), &files, 8, &Filters::default()).expect("the host accepts writes");

        assert_eq!(summary.files_checked, 41);
        assert_eq!(summary.files_failed, 1);
        assert_eq!(summary.findings, 40);
        assert!(host.errors().contains("broken.rs"), "{}", host.errors());
    }

    #[test]
    fn regression_admission_stops_at_the_retained_byte_budget() {
        assert_eq!(MAX_RETAINED_BYTES, 2 * MAX_FILE_BYTES);
        let largest = |_index: usize| MAX_FILE_BYTES + 1;
        let mut retained = Retained::new(4, &largest);
        let (tasks, queued) = bounded::<(usize, u64)>(16);
        let mut next_to_send = 0;

        super::fill_pipeline(&tasks, 4, &mut next_to_send, 0, 16, &mut retained).expect("the receiver is alive");
        assert_eq!(next_to_send, 2, "two of the largest checkable files fill the budget");
        assert_eq!(queued.try_recv(), Ok((0, MAX_FILE_BYTES)), "a worker learns what it may read");

        retained.release(0);
        super::fill_pipeline(&tasks, 4, &mut next_to_send, 1, 16, &mut retained).expect("the receiver is alive");
        assert_eq!(next_to_send, 3, "reporting one makes room for one more");
        assert_eq!(queued.len(), 2);
    }

    #[test]
    fn regression_a_file_that_grew_past_its_reservation_fails_instead_of_being_read() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = tree(&root, 1).remove(0);
        let profile = fixed();
        let context = FileCheckContext {
            profile: &profile,
            vocabulary: None,
            cache: None,
            tally_words: false,
        };

        let checked = super::check_one(context, &path, 4, &mut WorkerScratch::default());

        let error = checked.contents.expect_err("23 bytes do not fit a 4-byte reservation");
        assert!(error.contains("grew beyond 4 bytes"), "{error}");
        let _fits = super::check_one(context, &path, 23, &mut WorkerScratch::default())
            .contents
            .expect("23 bytes fit a 23-byte reservation");
    }

    #[test]
    fn regression_a_file_that_cannot_be_measured_is_reserved_the_most_a_check_reads() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

        assert_eq!(super::source_size(&root.join("missing.rs")), MAX_FILE_BYTES);
    }

    #[test]
    fn regression_counting_admits_files_against_the_retained_byte_budget() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let files = tree(&root, 6);
        let profile = fixed();
        let largest = |_index: usize| MAX_FILE_BYTES;

        // Only two of the largest files fit at once, so all six are counted only if each finished
        // file makes room for the next, whatever order the workers finish in.
        let admitted = super::tally_admitting(&profile, &files, 4, &largest);

        assert_eq!(admitted, super::tally(&profile, &files, 1));
        assert_eq!(admitted.get("qiuck").map(|usage| usage.count), Some(6));
    }

    #[test]
    fn regression_a_selection_too_large_to_buffer_takes_the_streaming_fallback() {
        let largest = |_index: usize| MAX_FILE_BYTES;
        let empty = |_index: usize| 0;

        assert!(super::fused_reservations(2, 2, &largest).is_some());
        assert!(
            super::fused_reservations(3, 2, &largest).is_none(),
            "three of the largest files exceed the byte budget"
        );
        assert!(super::fused_reservations(64, 1, &empty).is_some());
        assert!(
            super::fused_reservations(65, 1, &empty).is_none(),
            "more files than the count budget"
        );
        assert!(
            super::fused_reservations(96, 3, &empty).is_some(),
            "three jobs buffer twice their batch of 48"
        );
        assert!(super::fused_reservations(97, 3, &empty).is_none());
    }

    #[test]
    fn admission_keeps_no_more_tasks_outstanding_than_the_budget() {
        let small = |_index: usize| 1;
        let mut retained = Retained::new(10, &small);
        let (tasks, queued) = bounded::<(usize, u64)>(16);
        let mut next_to_send = 0;

        super::fill_pipeline(&tasks, 10, &mut next_to_send, 0, 2, &mut retained).expect("the receiver is alive");

        assert_eq!(next_to_send, 2);
        assert_eq!(queued.len(), 2);
    }

    #[test]
    fn a_file_turned_away_by_a_full_queue_gives_back_its_bytes() {
        let largest = |_index: usize| MAX_FILE_BYTES;
        let mut retained = Retained::new(3, &largest);
        let (tasks, queued) = bounded::<(usize, u64)>(1);
        let mut next_to_send = 0;

        super::fill_pipeline(&tasks, 3, &mut next_to_send, 0, 16, &mut retained).expect("the receiver is alive");
        assert_eq!(next_to_send, 1, "the queue holds one task");
        assert_eq!(queued.try_recv(), Ok((0, MAX_FILE_BYTES)));

        super::fill_pipeline(&tasks, 3, &mut next_to_send, 0, 16, &mut retained).expect("the receiver is alive");
        assert_eq!(next_to_send, 2, "file 1 fits beside file 0 once the queue has room");
        assert_eq!(queued.try_recv(), Ok((1, MAX_FILE_BYTES)));
    }

    #[test]
    fn a_parallel_run_reports_more_files_than_it_can_hold_at_once() {
        let missing: Vec<Utf8PathBuf> = (0..3)
            .map(|index| Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("missing-{index}.rs")))
            .collect();
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        // A file that cannot be measured is reserved the largest size, so only two are held at once
        // and the third is admitted only after the first is reported.
        let summary = execute(&mut host, &mut reporter, &fixed(), &missing, 2, &Filters::default()).expect("the host accepts writes");

        assert_eq!(summary.files_failed, 3);
    }

    #[test]
    fn a_selection_reports_variants_when_any_of_its_files_asks_for_them() {
        let profile = VendoredVariants::new();
        let reported = Utf8PathBuf::from("notes.txt");
        let vendored = Utf8PathBuf::from("vendor").join("notes.txt");

        assert!(super::reports_variants(&profile, &[reported, vendored.clone()]));
        assert!(!super::reports_variants(&profile, from_ref(&vendored)));
    }

    #[test]
    fn counting_reads_no_more_of_a_file_than_its_reservation() {
        let path = regression_fixture().join("src.rs");
        let size = fs::metadata(&path).expect("the checked-in fixture exists").len();
        let profile = fixed();

        let fits = super::tally_one(&profile, &path, size, &mut WorkerScratch::default());
        let grew = super::tally_one(&profile, &path, size - 1, &mut WorkerScratch::default());

        assert_eq!(fits.get("the").map(|usage| usage.count), Some(1));
        assert!(grew.is_empty(), "a file larger than its reservation is not counted");
    }

    #[test]
    fn an_oversized_file_is_a_named_failure_instead_of_an_unbounded_read() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("large.rs");
        let file = fs::File::create(&path).expect("created");
        file.set_len(MAX_FILE_BYTES + 1).expect("sparse file sized");
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute(&mut host, &mut reporter, &fixed(), from_ref(&path), 1, &Filters::default()).expect("report written");

        assert_eq!(summary.files_failed, 1);
        assert!(host.errors().contains(path.as_str()), "{}", host.errors());
        assert!(host.errors().contains("checking limit"), "{}", host.errors());
    }

    #[test]
    fn a_run_whose_output_stream_is_closed_stops_rather_than_carrying_on_writing() {
        // A report nobody can read is not worth checking the rest of the repository for, and the
        // failure has to reach the caller so that the exit status says what happened.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("bad.rs");
        fs::write(&path, "// the qiuck fox\n").expect("written");

        let mut host = BrokenHost::new();
        let mut reporter = TextReporter::new();

        let error = execute(&mut host, &mut reporter, &fixed(), &[path], 1, &Filters::default()).expect_err("the stream is closed");

        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn a_file_whose_settings_cannot_be_resolved_is_reported_like_an_unreadable_one() {
        // Settings are resolved per file, so a failure there is about this file — a word list an
        // override names that is not there — and the other files still deserve to be checked.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("unsettled.rs");
        fs::write(&path, "// the qiuck fox\n").expect("written");

        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute(&mut host, &mut reporter, &Unsettled, &[path], 1, &Filters::default()).expect("the host accepts writes");

        assert_eq!(summary.files_checked, 1);
        assert_eq!(summary.files_failed, 1);
        assert!(host.errors().contains("unsettled.rs"), "{}", host.errors());
        assert!(host.errors().contains("dictionary.language"), "{}", host.errors());
    }

    #[test]
    fn a_clean_run_still_finishes_the_report() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("good.rs");
        fs::write(&path, "// the quick brown fox\n").expect("written");

        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute(&mut host, &mut reporter, &fixed(), &[path], 0, &Filters::default()).expect("the host accepts writes");

        assert!(summary.is_clean());
        assert!(host.output().contains("no misspellings"), "{}", host.output());
    }

    #[test]
    fn text_matching_an_ignore_pattern_is_not_checked() {
        let config = Config {
            skip_patterns: vec![String::from("SPDX-[A-Za-z-]+: [^\n]*")],
            ..Config::default()
        };

        let findings = check(&config, Language::Rust, "// SPDX-Licence-Identifier: qiuck\n// the qiuck fox\n");

        // The one inside the header is gone; the one in ordinary prose is not.
        assert_eq!(words(&findings), vec!["qiuck"]);
    }

    #[test]
    fn a_word_only_partly_inside_an_ignored_stretch_is_still_ignored() {
        // A pattern that covers half a word is describing text the word belongs to, and reporting
        // the sticking-out half would be a finding nobody could act on.
        let config = Config {
            skip_patterns: vec![String::from("qiu")],
            ..Config::default()
        };

        let findings = check(&config, Language::Rust, "// the qiuck fox\n");

        assert!(findings.is_empty(), "{:?}", words(&findings));
    }

    #[test]
    fn a_policy_replacement_is_reported_even_when_the_word_is_spelled_correctly() {
        let config = Config {
            replacements: BTreeMap::from([(String::from("word"), String::from("term"))]),
            ..Config::default()
        };

        let findings = check(&config, Language::Rust, "// the word\n");

        let finding = findings.first().expect("one finding");
        assert_eq!(finding.word(), "word");
        assert_eq!(finding.expected(), Some("term"));
    }

    #[test]
    fn a_lowercase_replacement_covers_every_casing_and_a_capitalized_one_does_not() {
        let config = Config {
            replacements: BTreeMap::from([
                (String::from("word"), String::from("term")),
                (String::from("Fox"), String::from("Vixen")),
            ]),
            ..Config::default()
        };

        let findings = check(&config, Language::Rust, "// the Word the fox\n");

        // `Word` is caught by the lowercase entry; `fox` is not caught by the capitalized one.
        assert_eq!(words(&findings), vec!["Word"]);
    }

    #[test]
    fn replacements_are_reported_in_reading_order_with_the_misspellings() {
        let config = Config {
            replacements: BTreeMap::from([(String::from("word"), String::from("term"))]),
            ..Config::default()
        };

        let findings = check(&config, Language::Rust, "// the word qiuck word\n");

        assert_eq!(words(&findings), vec!["word", "qiuck", "word"]);
    }

    #[test]
    fn a_replacement_obeys_an_ignore_directive_like_any_other_finding() {
        let config = Config {
            replacements: BTreeMap::from([(String::from("word"), String::from("term"))]),
            ..Config::default()
        };

        let findings = check(&config, Language::Rust, "// the word  spellotron:ignore word\n");

        assert!(findings.is_empty(), "{:?}", words(&findings));
    }

    #[test]
    fn nothing_is_replaced_when_the_project_configures_no_replacements() {
        let findings = check(&Config::default(), Language::Rust, "// the word\n");

        assert!(findings.is_empty(), "{:?}", words(&findings));
    }

    #[test]
    fn a_file_is_checked_as_the_language_an_override_names() {
        // Without the override the extension is unknown and the file would be read as plain text,
        // where the code around the comment is prose and reported.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("thing.inc");
        fs::write(&path, "int zzblx(void); // the qiuck fox\n").expect("written");

        let config = Config {
            syntax: BTreeMap::from([(String::from("**/*.inc"), String::from("C"))]),
            ..Config::default()
        };

        let (_source, findings) = check_file(&checker(), &config, &path, None).expect("the file is read");

        assert_eq!(words(&findings), vec!["qiuck"]);
    }

    #[test]
    fn a_misspelled_file_name_is_reported_when_asked_for() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("qiuck_fox.rs");
        fs::write(&path, "// the quick brown fox\n").expect("written");

        let config = Config {
            segments: vec![SegmentKind::FileName],
            ..Config::default()
        };

        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();
        let profile = Fixed::new(config, checker());

        let summary = execute(&mut host, &mut reporter, &profile, &[path], 1, &Filters::default()).expect("the host accepts writes");

        assert_eq!(summary.findings, 1);
        assert!(host.output().contains("qiuck"), "{}", host.output());
    }

    #[test]
    fn a_file_name_finding_never_reaches_the_text_of_the_file() {
        // `spellotron fix` verifies every span against the file it is about to rewrite, so a
        // finding about the name — which has no position in the file — must not go through here.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("qiuck_fox.rs");
        fs::write(&path, "// the quick brown fox\n").expect("written");

        let config = Config {
            segments: vec![SegmentKind::FileName],
            ..Config::default()
        };

        let (_source, findings) = check_file(&checker(), &config, &path, None).expect("the file is read");

        assert!(findings.is_empty(), "{:?}", words(&findings));
    }

    #[test]
    fn a_correctly_spelled_file_name_is_reported_as_nothing_at_all() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("quick_fox.rs");
        fs::write(&path, "// the quick brown fox\n").expect("written");

        let config = Config {
            segments: vec![SegmentKind::FileName],
            ..Config::default()
        };

        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();
        let profile = Fixed::new(config, checker());

        let summary = execute(&mut host, &mut reporter, &profile, &[path], 1, &Filters::default()).expect("the host accepts writes");

        assert!(summary.is_clean());
    }

    #[test]
    fn names_are_left_alone_unless_asked_for() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("qiuck_fox.rs");
        fs::write(&path, "// the quick brown fox\n").expect("written");

        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute(&mut host, &mut reporter, &fixed(), &[path], 1, &Filters::default()).expect("the host accepts writes");

        assert!(summary.is_clean());
    }

    #[test]
    fn a_name_that_cannot_be_read_from_the_path_is_not_checked() {
        // A path ending in `..` has no file name of its own. Checking the whole path instead would
        // report the directories above it once per file beneath them.
        let config = Config {
            segments: vec![SegmentKind::FileName],
            ..Config::default()
        };

        assert!(super::check_name(&checker(), &config, Utf8Path::new("qiuck/.."), &mut WorkerScratch::default(),).is_none());
    }

    #[test]
    fn a_file_that_fails_before_its_contents_are_checked_still_has_its_name_checked() {
        let names = Fixed::new(
            Config {
                segments: vec![SegmentKind::FileName],
                ..Config::default()
            },
            checker(),
        );
        let broken_patterns = Fixed::new(
            Config {
                segments: vec![SegmentKind::FileName],
                skip_patterns: vec![String::from("[")],
                ..Config::default()
            },
            checker(),
        );
        let fixtures = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures");
        let name_of = |profile: &Fixed, path: &Utf8Path, mut name: NameFindings| {
            let resolved = profile.for_path(path).expect("fixed profile resolves");
            let _error = check_resolved_file_with_fused(
                &resolved,
                path,
                MAX_FILE_BYTES,
                None,
                &mut WorkerScratch::default(),
                None,
                false,
                Some(&mut name),
            )
            .expect_err("the contents cannot be checked");
            name.map(|(name, findings)| (name, words(&findings).join(" ")))
        };
        let stale = || Some((String::from("stale.md"), Vec::new()));

        assert_eq!(
            name_of(&names, &fixtures.join("qiuck.md"), None),
            Some((String::from("qiuck.md"), String::from("qiuck"))),
            "an unreadable file"
        );
        assert_eq!(
            name_of(&broken_patterns, &fixtures.join("empty.patch"), None),
            Some((String::from("empty.patch"), String::from("empty patch"))),
            "invalid skip patterns"
        );
        assert_eq!(
            name_of(&fixed(), &fixtures.join("qiuck.md"), stale()),
            None,
            "names are not checked"
        );
    }

    #[test]
    fn a_cache_entry_yields_name_findings_only_when_it_holds_some_for_a_named_file() {
        let config = Config {
            segments: vec![SegmentKind::FileName],
            ..Config::default()
        };
        let (_name, names) = super::check_name(&checker(), &config, Utf8Path::new("qiuck.md"), &mut WorkerScratch::default())
            .expect("the name is misspelled");
        let mut contents = check(&Config::default(), Language::Rust, "// qiuck");

        assert_eq!(super::take_name_findings(Utf8Path::new("project/qiuck.md"), &mut contents), None);
        assert_eq!(words(&contents), ["qiuck"]);

        let mut stored = names;
        assert_eq!(super::take_name_findings(Utf8Path::new("project/.."), &mut stored), None);
        assert_eq!(stored, []);
    }

    /// A layered profile over a checked-in fixture directory, with nothing bundled.
    fn layered(directory: &str, settings: &str) -> (Utf8PathBuf, crate::profile::Layered) {
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join(directory);
        let mut layers = crate::config::Layers::new();
        layers.push(
            crate::config::Source::Project(root.join("spellotron.toml")),
            toml::from_str(&format!(
                "[dictionary]\nsearch-paths=['.']\nuse-builtin-english-dictionary=false\n{settings}\n[vocabulary]\nuse-builtin-english-corrections=false\n"
            ))
            .expect("the literal layer is valid TOML"),
        );
        let profile = crate::profile::Layered::new(&layers, root.clone()).expect("the fixture directory and literal layer are valid");
        (root, profile)
    }

    #[test]
    fn settings_whose_checker_cannot_be_built_fail_checks_and_hovers_without_panicking() {
        let (root, profile) = layered("services/malformed", "language='broken'");
        let path = root.join("broken.aff");
        let resolved = profile.for_path(&path).expect("resolving settings does not parse the dictionary");
        let mut editor = EditorScratch::default();

        let _error = editor
            .check(&resolved, &path, Language::PlainText, "qiuck")
            .expect_err("the dictionary cannot be parsed");
        assert_eq!(editor.word_at(&resolved, &path, Language::PlainText, "qiuck", 0), None);
        let _error = check_resolved_file_with(&resolved, &path, None, &mut WorkerScratch::default(), None)
            .expect_err("the dictionary cannot be parsed");
    }

    #[test]
    fn views_select_files_by_their_path_relative_to_the_project_root() {
        let (root, profile) = layered(
            "fix",
            "[[views]]\npaths=['doc.json']\nformat='json'\n[[views.select]]\npath='info.description'\nkind='prose'\n[[views]]\npaths=['en_US.dic']\nformat='json'",
        );
        let document = root.join("doc.json");
        let resolved = profile.for_path(&document).expect("the literal layer resolves");
        let mut editor = EditorScratch::default();

        let findings = editor
            .check(
                &resolved,
                &document,
                Language::Json,
                r#"{"info": {"description": "the qiuck world"}}"#,
            )
            .expect("the checker builds");
        assert_eq!(words(findings), ["qiuck"]);

        let counted = super::tally_one(&profile, &root.join("en_US.dic"), MAX_FILE_BYTES, &mut WorkerScratch::default());
        assert!(counted.is_empty(), "a word list that is not JSON yields nothing through its view");
    }

    // ---------- Fused variant pipeline regression tests ----------

    /// Checks with the fused variant pipeline: `fuse_variants = true`, no pre-computed vocabulary.
    fn checked_fused(source: &str, settings: &Config) -> (TempDir, String, Summary) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("terms.md");
        fs::write(&path, source).expect("written");

        let files = [path];
        let profile = Fixed::new(settings.clone(), checker());
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let filters = Filters {
            fuse_variants: settings.report_english_variants,
            ..Filters::default()
        };

        let summary = execute(&mut host, &mut reporter, &profile, &files, 1, &filters).expect("the host accepts writes");

        (guard, host.output().to_owned(), summary)
    }

    #[test]
    fn fused_variant_pipeline_reports_the_minority_spelling() {
        let (_guard, output, summary) = checked_fused(
            "The catalog the catalog the catalog the catalog.\n\nThe catalogue.\n",
            &spelling_two_ways(),
        );

        assert_eq!(summary.findings, 1, "{output}");
        assert!(
            output.contains("variant: `catalogue` is one of two spellings this project uses"),
            "{output}"
        );
        assert!(output.contains("the project writes `catalog` 4 times, first at"), "{output}");
    }

    #[test]
    fn fused_variant_pipeline_matches_pre_computed_vocabulary_findings() {
        let source = "The catalog the catalog the catalog the catalog.\n\nThe catalogue.\n";
        let settings = spelling_two_ways();

        let (_guard1, pre_output, pre_summary) = checked_with_counts(source, &settings);
        let (_guard2, fused_output, fused_summary) = checked_fused(source, &settings);

        assert_eq!(
            pre_summary.findings, fused_summary.findings,
            "pre: {pre_output}\nfused: {fused_output}"
        );
        assert_eq!(
            pre_output.contains("variant:"),
            fused_output.contains("variant:"),
            "pre: {pre_output}\nfused: {fused_output}"
        );
    }

    #[test]
    fn fused_variant_pipeline_is_clean_when_all_words_are_spelled_one_way() {
        let (_guard, output, summary) = checked_fused("The catalog the catalog.\n", &spelling_two_ways());

        assert_eq!(summary.findings, 0, "{output}");
    }

    #[test]
    fn fused_variant_pipeline_ignores_pairs_the_dictionary_does_not_know() {
        let (_guard, output, _summary) = checked_fused("The catalogs the catalogs the catalogues.\n", &spelling_two_ways());

        assert!(!output.contains("variant:"), "{output}");
    }

    #[test]
    fn fused_variant_pipeline_respects_suppression_directives() {
        let (_guard, output, summary) = checked_fused(
            "The catalog the catalog the catalog the catalog.\n\nThe catalogue. <!-- spellotron:ignore catalogue -->\n",
            &spelling_two_ways(),
        );

        assert_eq!(summary.findings, 0, "{output}");
    }

    #[test]
    fn fused_variant_pipeline_respects_ignored_patterns() {
        let settings = Config {
            skip_patterns: vec![String::from("The catalogue")],
            ..spelling_two_ways()
        };

        let (_guard, output, summary) = checked_fused("The catalog the catalog the catalog the catalog.\n\nThe catalogue.\n", &settings);

        assert_eq!(summary.findings, 0, "{output}");
    }

    #[test]
    fn fused_variant_pipeline_works_with_multiple_threads() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let mut files = Vec::new();

        // Create several files, most using "catalog", one using "catalogue".
        for index in 0..8 {
            let path = root.join(format!("f{index:02}.md"));
            if index < 7 {
                fs::write(&path, "The catalog the catalog.\n").expect("written");
            } else {
                fs::write(&path, "The catalogue.\n").expect("written");
            }
            files.push(path);
        }

        let settings = spelling_two_ways();
        let profile = Fixed::new(settings, checker());
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let filters = Filters {
            fuse_variants: true,
            ..Filters::default()
        };

        let summary = execute(&mut host, &mut reporter, &profile, &files, 4, &filters).expect("checked");

        assert_eq!(summary.findings, 1, "{}", host.output());
        assert!(host.output().contains("variant: `catalogue`"), "{}", host.output());
        assert!(host.output().contains("catalog` 14 times"), "{}", host.output());
    }

    #[test]
    fn fused_variant_pipeline_is_disabled_when_variants_are_not_requested() {
        let (_guard, output, summary) = checked_fused(
            "The catalog the catalog the catalog the catalog.\n\nThe catalogue.\n",
            &Config::default(),
        );

        assert_eq!(summary.findings, 0, "{output}");
        assert!(!output.contains("variant:"), "{output}");
    }

    #[test]
    fn fused_variant_pipeline_preserves_spelling_findings_alongside_variants() {
        let source = "The catalog the catalog the catalog the catalog.\n\nThe catalogue qiuck.\n";

        let (_guard, output, summary) = checked_fused(source, &spelling_two_ways());

        assert!(summary.findings >= 2, "both spelling and variant: {output}");
        assert!(output.contains("variant: `catalogue`"), "{output}");
        assert!(output.contains("qiuck"), "{output}");
    }

    #[test]
    fn fused_variant_pipeline_handles_unreadable_files_without_losing_tallies() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let bad = root.join("bad.md");
        let good1 = root.join("catalog1.md");
        let good2 = root.join("catalog2.md");
        let minority = root.join("catalogue.md");
        fs::write(&bad, [0xff, 0xfe]).expect("written");
        fs::write(&good1, "The catalog the catalog.\n").expect("written");
        fs::write(&good2, "The catalog the catalog.\n").expect("written");
        fs::write(&minority, "The catalogue.\n").expect("written");

        let settings = spelling_two_ways();
        let profile = Fixed::new(settings, checker());
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let filters = Filters {
            fuse_variants: true,
            ..Filters::default()
        };

        let summary = execute(&mut host, &mut reporter, &profile, &[bad, good1, good2, minority], 1, &filters).expect("checked");

        assert_eq!(summary.files_failed, 1);
        assert_eq!(summary.findings, 1, "{}", host.output());
        assert!(host.output().contains("variant: `catalogue`"), "{}", host.output());
    }

    /// A fused run counts every file, including those a previous run left in the findings cache.
    ///
    /// A cache hit skips the checker callback that tallies and observes words, so a fused run
    /// that used the cache would build its vocabulary from only the files that missed.
    #[test]
    fn the_fused_pipeline_counts_files_the_findings_cache_already_holds() {
        // Two files: majority uses "catalog", minority uses "catalogue". With the findings
        // cache populated for the majority file, a naive fused pipeline that uses the cache
        // would skip the checker callback for that file, producing no observations and an
        // incomplete vocabulary. The variant finding would be lost.
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let majority = root.join("catalog.md");
        let minority = root.join("catalogue.md");
        fs::write(&majority, "The catalog the catalog the catalog.\n").expect("written");
        fs::write(&minority, "The catalogue.\n").expect("written");

        let settings = spelling_two_ways();
        let profile = Fixed::new(settings, checker());

        // First run: populate the cache (non-fused path).
        {
            let mut host = BufferHost::new();
            let mut reporter = TextReporter::new();
            let filters = Filters {
                fuse_variants: false,
                ..Filters::default()
            };
            let _summary = execute(
                &mut host,
                &mut reporter,
                &profile,
                &[majority.clone(), minority.clone()],
                1,
                &filters,
            )
            .expect("first run");
        }

        // Second run: fused pipeline. If the cache were not bypassed, the majority file's
        // observations would be missing, the vocabulary would be incomplete, and the variant
        // finding would not appear.
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();
        let filters = Filters {
            fuse_variants: true,
            ..Filters::default()
        };
        let summary = execute(&mut host, &mut reporter, &profile, &[majority, minority], 1, &filters).expect("fused run");

        assert_eq!(
            summary.findings,
            1,
            "variant must be found even with a warm cache: {}",
            host.output()
        );
        assert!(host.output().contains("variant: `catalogue`"), "{}", host.output());
    }

    /// The fused pipeline reports what a check against a vocabulary counted beforehand reports.
    #[test]
    fn fused_and_precomputed_vocabularies_report_the_same_findings() {
        let source = "The catalog the catalog the catalog the catalog.\n\nThe catalogue qiuck.\n";
        let settings = spelling_two_ways();

        let (_guard1, pre_output, pre_summary) = checked_with_counts(source, &settings);
        let (_guard2, fused_output, fused_summary) = checked_fused(source, &settings);

        // Both paths must find the same number of findings.
        assert_eq!(
            pre_summary.findings, fused_summary.findings,
            "single-callback must match pre-pass: pre={pre_output}\nfused={fused_output}"
        );
        // Both must report the variant.
        assert!(pre_output.contains("variant:"), "pre-pass: {pre_output}");
        assert!(fused_output.contains("variant:"), "fused: {fused_output}");
        // Both must report the spelling error.
        assert!(pre_output.contains("qiuck"), "pre-pass: {pre_output}");
        assert!(fused_output.contains("qiuck"), "fused: {fused_output}");
    }

    /// Variant findings, resolved after the file is checked, still come out in span order.
    #[test]
    fn variant_findings_are_reported_in_source_order_with_spelling_findings() {
        // "qiuck" (misspelling at offset ~4) followed by "catalogue" (variant) later in the
        // file. The findings must be in span order.
        let source = "The qiuck catalog the catalog the catalog the catalog.\n\nThe catalogue.\n";

        let (_guard, output, summary) = checked_fused(source, &spelling_two_ways());

        assert!(summary.findings >= 2, "both spelling and variant: {output}");

        // Parse finding positions from the output and verify they are in order.
        let finding_count = output
            .lines()
            .filter(|line| line.contains("qiuck") || line.contains("catalogue"))
            .count();
        assert!(finding_count >= 2, "expected 2+ finding lines: {output}");

        // The spelling error "qiuck" appears before "catalogue" in the source, so it must
        // appear before the variant in the output.
        let qiuck_pos = output.find("qiuck").expect("qiuck in output");
        let catalogue_pos = output.find("catalogue").expect("catalogue in output");
        assert!(qiuck_pos < catalogue_pos, "spelling must precede variant in output: {output}");
    }

    /// A replacement and a variant at the same span are reported once, as the replacement.
    #[test]
    fn a_replacement_and_a_variant_on_one_word_report_only_the_replacement() {
        // Configure a replacement for "catalogue" → "catalog", and enable variants.
        // Both the replacement and the variant would fire on the same word. With a single
        // arbitration pass, the replacement (higher precedence) wins.
        let config = Config {
            replacements: BTreeMap::from([(String::from("catalogue"), String::from("catalog"))]),
            report_english_variants: true,
            ..Config::default()
        };

        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("terms.md");
        fs::write(&path, "The catalog the catalog the catalog the catalog.\n\nThe catalogue.\n").expect("written");

        let profile = Fixed::new(config, checker());
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let filters = Filters {
            fuse_variants: true,
            ..Filters::default()
        };

        let summary = execute(&mut host, &mut reporter, &profile, &[path], 1, &filters).expect("checked");

        // Only one finding for "catalogue", not two.
        assert_eq!(summary.findings, 1, "duplicate must be eliminated: {}", host.output());
        // The replacement should win over the variant.
        assert!(
            host.output().contains("replace:"),
            "replacement must win over variant: {}",
            host.output()
        );
        assert!(
            !host.output().contains("variant:"),
            "variant must be eliminated by arbitration: {}",
            host.output()
        );
    }

    /// A fused run with more files than it buffers counts them first and still reports variants.
    #[test]
    fn fused_runs_too_large_to_buffer_still_report_variants() {
        // Create more files than the budget allows (budget = batch_size(jobs) * 2, at least 64).
        // With jobs=1, batch_size(1) = 16, so budget = max(32, 64) = 64.
        // Create 65 files to trigger the fallback.
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let mut files = Vec::new();

        for i in 0..65 {
            let path = root.join(format!("file{i:03}.md"));
            if i < 64 {
                fs::write(&path, "The catalog the catalog.\n").expect("written");
            } else {
                fs::write(&path, "The catalogue.\n").expect("written");
            }
            files.push(path);
        }

        let settings = spelling_two_ways();
        let profile = Fixed::new(settings, checker());
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let filters = Filters {
            fuse_variants: true,
            ..Filters::default()
        };

        // This triggers the fallback path because file count > budget.
        let summary = execute(&mut host, &mut reporter, &profile, &files, 1, &filters).expect("fallback run");

        // The variant must still be found via the fallback (pre-pass + streaming).
        assert_eq!(summary.findings, 1, "fallback must find the variant: {}", host.output());
        assert!(host.output().contains("variant: `catalogue`"), "{}", host.output());
    }
}
