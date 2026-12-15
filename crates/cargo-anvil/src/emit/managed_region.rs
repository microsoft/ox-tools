// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Driver for a single managed region.
//!
//! Given the host file's current text, a region id, and the rendered
//! region body, this module locates the region (if present), consults the
//! manifest, computes the decision, and returns a [`PlanItem`] ready to be
//! applied.
//!
//! The host text is supplied by the caller rather than read here, so that
//! multiple regions targeting the same host file compose: the caller
//! threads an accumulating in-memory host text (seeded from disk) through
//! every region, and each region splices on top of the previous one's
//! result instead of re-reading the original disk state.

use std::collections::BTreeSet;

use ohno::{AppError, app_err};
use toml_edit::DocumentMut;

use crate::checksum::checksum_str;
#[cfg(test)]
use crate::decision::Decision;
use crate::manifest::Manifest;
use crate::plan::{PlanItem, Target};
use crate::region::{
    CommentSyntax, HostScanner, RegionPlacement, TomlAdoption, adopt_unmanaged_toml_tables, legacy_lint_region_id, lint_region_placement,
    mask_retiring_toml_regions as mask_retiring_managed_regions, metadata_region_placement, render_body_with_newline, start_region_offset,
    text_newline, toml_region_ids as managed_region_ids, upsert_located_region_with_newline,
};

/// What the reader should do about a refused region.
///
/// Three of these classify a failed TOML splice, where the refusal message
/// quotes the parser either way and only the remedy distinguishes the faults;
/// the fourth is not about TOML at all. They are not interchangeable. Sending
/// a reader to reconcile a hand-written table when both sides are anvil's own
/// — or when no table was ever parsed, as in an edited retirement — wastes
/// their time on a file they did not write, and it is the failure mode a
/// generic remedy produces every run, for as long as the fault lasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalRemedy {
    /// The host does not parse as it already stands. Nothing this pass writes
    /// caused it and nothing this pass omits will fix it.
    HostAlreadyUnparsable,
    /// The host parses today and stops parsing only because two managed
    /// regions declare the same table. Nothing hand-written participates.
    BetweenManagedRegions,
    /// The region collides with a table the repository wrote.
    HandWrittenTable,
    /// The catalog rendered TOML that does not parse even without any host
    /// content. Repository edits cannot repair the generated body.
    InvalidGeneratedToml,
    /// The catalog rendered JSON that does not parse even without any host
    /// content. Repository edits cannot repair the generated body.
    InvalidGeneratedJson,
    /// The region is live, but its body on disk matches neither the body anvil
    /// last generated nor the current template. Nothing was parsed and no
    /// table collided; the host's format is irrelevant.
    EditedRegion,
    /// The region's marker lines do not form a usable pair, so no boundary can
    /// be proven for whatever sits between them.
    MalformedMarkers,
    /// JSON-aware marker scanning cannot finish because repository text has an
    /// unterminated string or block comment.
    IncompleteJsonScan,
    /// Retirement cannot uniquely identify which marker syntax owns the
    /// recorded body, or malformed XML prevents proving marker absence.
    RetirementInference,
    /// The catalog declares a different marker syntax for an existing region.
    SyntaxChange,
    /// An XML host has no safe complete-line insertion point inside its root.
    XmlPlacement,
    /// An existing region owns the selected array or a separator needed for adoption.
    EnclosingOwnership,
    /// A neighboring change would remove delimiters or change a live array's table membership.
    ArrayDependency,
    /// Paired markers are outside the selected array or split one of its values.
    MisplacedArrayMarkers,
    /// The selected item or one of its parents has an incompatible TOML type.
    ArrayShape,
    /// Creating a missing array would replace existing source bytes rather than insert.
    ArrayScaffold,
    /// The catalog no longer declares the region, so it was due for removal,
    /// but its body carries edits anvil did not write. Nothing was parsed and
    /// no table collided; the host's format is irrelevant, so this reaches
    /// non-TOML hosts too.
    EditedRetirement,
}

/// A managed region that could not be planned: why, and what to do about it.
#[derive(Debug)]
pub struct ManagedRegionRefusal {
    /// The account of what went wrong, quoted into the refusal.
    pub reason: AppError,
    /// Which fault produced it.
    pub remedy: RefusalRemedy,
}

impl ManagedRegionRefusal {
    pub(crate) fn new(reason: AppError, remedy: RefusalRemedy) -> Self {
        Self { reason, remedy }
    }
}

/// A refused TOML splice: what the parser said, and what to do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TomlHostRefusal {
    /// The parser's own account of why the composed host does not read.
    pub reason: String,
    /// Which fault produced it.
    pub remedy: RefusalRemedy,
}

/// Inputs that identify and render one managed region.
#[derive(Clone, Copy)]
pub struct ManagedRegionRequest<'a> {
    /// Repo-root-relative forward-slash path of the host file.
    pub host_relpath: &'a str,
    /// Stable identifier written into the region sentinels.
    pub region_id: &'a str,
    /// Template content rendered between the sentinels using the host's line endings.
    pub rendered_body: &'a str,
    /// Comment flavor used by the host file.
    pub syntax: CommentSyntax,
    /// Required position of the region within the host file.
    pub placement: RegionPlacement,
    /// Original host style, captured before marker cleanup or adoption.
    pub newline: Option<&'a str>,
}

impl ManagedRegionRequest<'_> {
    #[cfg(test)]
    fn at_end<'a>(host_relpath: &'a str, region_id: &'a str, rendered_body: &'a str, syntax: CommentSyntax) -> ManagedRegionRequest<'a> {
        ManagedRegionRequest {
            host_relpath,
            region_id,
            rendered_body,
            syntax,
            placement: RegionPlacement::End,
            newline: None,
        }
    }
}

/// Compute the [`PlanItem`] for a managed region.
///
/// `host_text` is the host file's current content — `None`
/// when the host file does not (yet) exist — which for the second and
/// later regions in one host is the in-memory result of splicing the
/// earlier regions, not the original disk state. `request` identifies
/// the host and region and carries its rendered body, comment flavor,
/// and placement.
///
/// If the host text is `None`, the region is treated as a `Write` and
/// the spliced output will be just the rendered region (sentinels + body).
///
/// # Errors
///
/// Returns the fault that stopped the region being planned, classified so the
/// caller can offer the remedy that actually applies.
#[cfg(test)]
pub(crate) fn plan_managed_region(
    manifest: &Manifest,
    host_text: Option<&str>,
    request: ManagedRegionRequest<'_>,
) -> Result<PlanItem, ManagedRegionRefusal> {
    plan_managed_region_with_scanner(manifest, host_text, request, HostScanner::for_path(request.host_relpath))
}

pub(crate) fn plan_managed_region_with_scanner(
    manifest: &Manifest,
    host_text: Option<&str>,
    request: ManagedRegionRequest<'_>,
    scanner: HostScanner,
) -> Result<PlanItem, ManagedRegionRefusal> {
    plan_region_with_splice(manifest, host_text, request, scanner, || splice(scanner, host_text, request))
}

pub(crate) fn plan_region_with_splice(
    manifest: &Manifest,
    host_text: Option<&str>,
    request: ManagedRegionRequest<'_>,
    scanner: HostScanner,
    splice: impl FnOnce() -> Result<String, ManagedRegionRefusal>,
) -> Result<PlanItem, ManagedRegionRefusal> {
    let ManagedRegionRequest {
        host_relpath,
        region_id,
        rendered_body,
        syntax,
        placement,
        newline,
    } = request;
    // #[gamma::skip(literal.str_to_xyzzy, reason = "both empty and xyzzy contain no line ending, so missing hosts still infer LF")]
    let fallback_host = host_text.unwrap_or("");
    let newline = newline.unwrap_or_else(|| text_newline(fallback_host));
    let rendered_body = render_body_with_newline(rendered_body, newline);
    let template_checksum = checksum_str(&rendered_body);
    // Case-insensitively, as the retirement path does. `push_region_at`
    // resolves the host to its on-disk spelling, so after a rename such as
    // `Deny.toml` to `deny.toml` an exact lookup misses the lock entry, and a
    // clean generated body then reads as an edit -- refused every run until
    // someone empties it by hand.
    let last_rendered = manifest.region_checksum(host_relpath, region_id);

    let disk_region = match host_text {
        None => None,
        Some(text) => scanner
            .find(text, region_id, syntax)
            .map_err(|error| ManagedRegionRefusal::new(error, RefusalRemedy::MalformedMarkers))?,
    };
    let disk_checksum = disk_region.as_ref().map(|region| checksum_str(region.body_str()));
    let needs_reposition = placement == RegionPlacement::Start
        && disk_region.as_ref().is_some_and(|region| {
            let text = host_text.expect("disk_region can only be present when host_text was present");
            region.start_line.start != start_region_offset(text, syntax)
        });

    let target = Target::Region {
        host: host_relpath.to_owned(),
        id: region_id.to_owned(),
    };
    if disk_checksum.as_deref() == Some(&template_checksum) && !needs_reposition {
        return Ok(PlanItem::insync(target, template_checksum));
    }
    if disk_region.as_ref().is_some_and(|region| !region.is_empty())
        && disk_checksum.as_deref() != last_rendered
        && disk_checksum.as_deref() != Some(&template_checksum)
    {
        return Err(ManagedRegionRefusal::new(
            app_err!(
                "the managed region contains edits that do not match its last render or the current template. \
                 Restore its generated content, or empty its body to regenerate it; keep user settings outside the sentinels"
            ),
            RefusalRemedy::EditedRegion,
        ));
    }
    if let Some(legacy_id) = legacy_lint_region_id(region_id)
        && let Some(text) = host_text
        && let Some(legacy_region) = scanner
            .find(text, legacy_id, syntax)
            .map_err(|error| ManagedRegionRefusal::new(error, RefusalRemedy::MalformedMarkers))?
    {
        let recorded_checksum = manifest.region_checksum(host_relpath, legacy_id);
        if recorded_checksum.is_none() {
            return Err(ManagedRegionRefusal::new(
                app_err!(
                    "the host contains legacy managed region '{legacy_id}', but the manifest does not record it as owned. \
                     Refusing to add replacement lint regions alongside an orphan that cargo-anvil cannot retire."
                ),
                RefusalRemedy::EditedRetirement,
            ));
        }
        let disk_checksum = checksum_str(legacy_region.body_str());
        if !legacy_region.is_empty() && recorded_checksum != Some(disk_checksum.as_str()) {
            return Err(ManagedRegionRefusal::new(
                app_err!(
                    "legacy managed region '{legacy_id}' contains edits that do not match its last render. \
                     Restore its generated content, or empty its body before migrating to the replacement lint regions."
                ),
                RefusalRemedy::EditedRetirement,
            ));
        }
    }
    let spliced = splice()?;
    scanner
        .validate_marker_scan(&spliced)
        .map_err(|error| ManagedRegionRefusal::new(error, RefusalRemedy::InvalidGeneratedJson))?;
    if scanner == HostScanner::Json {
        let region = scanner
            .find(&spliced, region_id, syntax)
            .map_err(|error| ManagedRegionRefusal::new(error, RefusalRemedy::InvalidGeneratedJson))?
            .ok_or_else(|| {
                ManagedRegionRefusal::new(
                    app_err!("the generated region's sentinels are not visible after writing the host"),
                    RefusalRemedy::InvalidGeneratedJson,
                )
            })?;
        if checksum_str(region.body_str()) != template_checksum {
            return Err(ManagedRegionRefusal::new(
                app_err!("the generated region body is not preserved between its sentinels after writing the host"),
                RefusalRemedy::InvalidGeneratedJson,
            ));
        }
    }
    Ok(PlanItem::write_region(
        host_relpath,
        region_id,
        rendered_body,
        spliced,
        template_checksum,
    ))
}

/// Why writing `request`'s region into its TOML host would produce a file
/// TOML cannot read, if it would.
///
/// This is the backstop for the whole class of failure behind issue #148:
/// splicing a region that declares a whole table beside a hand-written copy of
/// that table yields two identical headers, which TOML rejects outright — and
/// the generator had already rewritten the file and recorded the region by the
/// time anything noticed. Adoption resolves the cases it can model; this
/// catches whatever is left by asking the parser, rather than by enumerating
/// shapes.
///
/// Both introducing a region and updating one are checked. An update used to
/// be assumed safe, on the grounds that replacing a region where it stands
/// cannot add a header — but the *body* can: a template that gains a table the
/// host already declares by hand collides on the next run, from a host that
/// was perfectly valid before it.
///
/// `retiring` names the managed regions this pass removes from the host. They
/// are blanked and everything else is judged as written, so a migration that is
/// about to become valid is not refused while a sibling that is *staying* is
/// still seen. The alternative — masking every region but this one — is what
/// let two regions of the catalog compose into a duplicate header with neither
/// able to see it.
///
/// Returns `None` for a host that is not TOML and for a splice whose result
/// parses.
#[must_use]
pub fn toml_introduction_refusal(
    host_text: Option<&str>,
    request: ManagedRegionRequest<'_>,
    retiring: &BTreeSet<String>,
) -> Option<TomlHostRefusal> {
    toml_introduction_refusal_with_scanner(host_text, request, retiring, HostScanner::for_path(request.host_relpath))
}

pub(crate) fn toml_introduction_refusal_with_scanner(
    host_text: Option<&str>,
    request: ManagedRegionRequest<'_>,
    retiring: &BTreeSet<String>,
    scanner: HostScanner,
) -> Option<TomlHostRefusal> {
    let ManagedRegionRequest {
        host_relpath,
        region_id,
        rendered_body,
        syntax,
        ..
    } = request;
    if scanner != HostScanner::Toml {
        return None;
    }
    let base = host_text.unwrap_or("");
    // A malformed region is a separate diagnosis, raised by the planner.
    if scanner.find(base, region_id, syntax).is_err() {
        return None;
    }

    let spliced = match splice(scanner, host_text, request) {
        Err(refusal) => {
            return Some(TomlHostRefusal {
                reason: refusal.reason.to_string(),
                remedy: refusal.remedy,
            });
        }
        Ok(spliced) => spliced,
    };
    let error = mask_retiring_managed_regions(&spliced, syntax, retiring)
        .parse::<DocumentMut>()
        .err()?;
    Some(TomlHostRefusal {
        reason: format!("splicing the region would leave {host_relpath} unparsable as TOML: {error}"),
        remedy: classify_refusal(base, &spliced, rendered_body, region_id, syntax, retiring),
    })
}

/// Which of the four faults produced a failing whole-host parse.
///
/// The order matters, because only one of them is this region's doing. A host
/// that already fails to parse fails again whatever is spliced into it, so it
/// is diagnosed first — otherwise an unrelated region inherits the blame for a
/// collision it has no table in common with, and the reader is sent to
/// reconcile a table the region never mentions.
///
/// Once the base is known good, masking every *other* managed region answers
/// the remaining question: if the splice parses without them, the collision
/// needs one of them and nothing hand-written is involved.
fn classify_refusal(
    base: &str,
    spliced: &str,
    rendered_body: &str,
    region_id: &str,
    syntax: CommentSyntax,
    retiring: &BTreeSet<String>,
) -> RefusalRemedy {
    if mask_retiring_managed_regions(base, syntax, retiring)
        .parse::<DocumentMut>()
        .is_err()
    {
        return RefusalRemedy::HostAlreadyUnparsable;
    }
    if rendered_body.parse::<DocumentMut>().is_err() {
        return RefusalRemedy::InvalidGeneratedToml;
    }
    let others: BTreeSet<String> = managed_region_ids(spliced, syntax)
        .into_iter()
        .filter(|id| id != region_id)
        .collect();
    if mask_retiring_managed_regions(spliced, syntax, &others)
        .parse::<DocumentMut>()
        .is_ok()
    {
        RefusalRemedy::BetweenManagedRegions
    } else {
        RefusalRemedy::HandWrittenTable
    }
}

fn splice(scanner: HostScanner, host_text: Option<&str>, request: ManagedRegionRequest<'_>) -> Result<String, ManagedRegionRefusal> {
    let ManagedRegionRequest {
        host_relpath,
        region_id,
        rendered_body,
        syntax,
        placement,
        newline,
    } = request;
    let base = host_text.unwrap_or("");
    let newline = newline.unwrap_or_else(|| text_newline(base));

    // Writing a region into a TOML host: adopt any hand-written copy of the
    // tables the body declares, rather than appending a duplicate that TOML
    // will refuse to parse.
    //
    // This runs on updates as well as introductions. It was once scoped to
    // introductions, on the reasoning that replacing an existing region in
    // place cannot add a header — true of the splice, but not of the body: a
    // template that gains a table the host declares by hand collides on the
    // next run. Reconciling it here is what spares the user an edit they would
    // have to reverse-engineer, since the correct one (drop the header, move
    // the extras below the closing sentinel) is not something a diagnostic can
    // usefully describe. On an ordinary update there is nothing to adopt:
    // adoption masks every managed region before parsing, so tables the region
    // already owns are invisible and it returns `Unchanged`.
    let adopted;
    let mut residue = String::new();
    let base = if scanner == HostScanner::Toml {
        match adopt_unmanaged_toml_tables(base, rendered_body, syntax) {
            TomlAdoption::Unchanged => base,
            TomlAdoption::Adopted { text, residue: kept } => {
                residue = kept;
                adopted = text;
                adopted.as_str()
            }
            TomlAdoption::Conflict {
                table,
                key,
                managed,
                hand_written,
            } => {
                return Err(ManagedRegionRefusal::new(
                    app_err!(
                        "{host_relpath} declares `{key}` in `[{table}]` as {hand_written}, but the managed \
                         region '{region_id}' declares it as {managed}. Adopting the table would discard \
                         one of them and keeping both would repeat the key, which TOML rejects."
                    ),
                    RefusalRemedy::HandWrittenTable,
                ));
            }
            TomlAdoption::Unrelocatable { table, tail_table } => {
                return Err(ManagedRegionRefusal::new(
                    app_err!(
                        "{host_relpath} declares settings in `[{table}]` that the managed region \
                         '{region_id}' does not, and the region's body ends in `[{tail_table}]`, so \
                         re-emitting them after the region would make them settings of `[{tail_table}]` \
                         instead. Remove them from `[{table}]` and re-run."
                    ),
                    RefusalRemedy::HandWrittenTable,
                ));
            }
        }
    } else {
        base
    };

    let placement = if syntax == CommentSyntax::Hash {
        lint_region_placement(region_id, Some(base))
            .or_else(|| metadata_region_placement(region_id, Some(base)))
            .unwrap_or(placement)
    } else {
        placement
    };
    let region = scanner
        .find(base, region_id, syntax)
        .map_err(|error| ManagedRegionRefusal::new(error, RefusalRemedy::MalformedMarkers))?;
    let spliced = upsert_located_region_with_newline(base, region_id, rendered_body, syntax, placement, newline, region);
    scanner
        .insert_after(&spliced, region_id, &residue, syntax)
        .map_err(|error| ManagedRegionRefusal::new(error, RefusalRemedy::MalformedMarkers))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::region::find_region;

    const SYN: CommentSyntax = CommentSyntax::Hash;

    #[test]
    fn invalid_splice_returns_a_scan_refusal_instead_of_panicking() {
        let request = ManagedRegionRequest::at_end("settings.json", "r", "body\n", CommentSyntax::SlashSlash);
        let refusal = plan_region_with_splice(&Manifest::default(), None, request, HostScanner::Json, || {
            Ok("/* unterminated".to_owned())
        })
        .unwrap_err();
        assert_eq!(refusal.remedy, RefusalRemedy::InvalidGeneratedJson);
        assert_eq!(
            refusal.reason.to_string(),
            "JSON-like host contains an unterminated block comment; close it before managing regions"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "native reconciliation/adoption policy")]
    fn adopted_residue_cannot_be_inserted_after_duplicate_generated_markers() {
        let refusal = splice(
            HostScanner::Toml,
            Some("[settings]\nmanaged = true\nuser = 'kept'\n"),
            request("settings.toml", "r", "# >>> anvil-managed: r\n[settings]\nmanaged = true\n"),
        )
        .unwrap_err();
        assert_eq!(refusal.remedy, RefusalRemedy::MalformedMarkers);
        assert_eq!(refusal.reason.to_string(), "duplicate opening sentinel for region 'r'");
    }
    #[test]
    fn line_scanned_splices_do_not_require_json_style_visible_sentinels() {
        let item = plan_region_with_splice(
            &Manifest::default(),
            None,
            request("ordinary.txt", "r", "body\n"),
            HostScanner::Lines,
            || Ok("opaque host output\n".to_owned()),
        )
        .unwrap();
        assert_eq!(item.spliced_host.as_deref(), Some("opaque host output\n"));
        assert_eq!(item.rendered.as_deref(), Some("body\n"));
    }

    fn request<'a>(host_relpath: &'a str, region_id: &'a str, rendered_body: &'a str) -> ManagedRegionRequest<'a> {
        ManagedRegionRequest::at_end(host_relpath, region_id, rendered_body, SYN)
    }

    #[test]
    fn json_splice_requires_visible_matching_generated_region() {
        let request = ManagedRegionRequest::at_end("config.json", "r", "body\n", CommentSyntax::SlashSlash);
        let missing = plan_region_with_splice(&Manifest::default(), None, request, HostScanner::Json, || {
            Ok("{\"value\":true}\n".to_owned())
        })
        .unwrap_err();
        assert_eq!(missing.remedy, RefusalRemedy::InvalidGeneratedJson);
        assert!(missing.reason.to_string().contains("sentinels are not visible"));

        let mismatch = plan_region_with_splice(&Manifest::default(), None, request, HostScanner::Json, || {
            Ok(concat!("{\n", "// >>> anvil-managed: r\n", "other\n", "// <<< anvil-managed: r\n", "}\n",).to_owned())
        })
        .unwrap_err();
        assert_eq!(mismatch.remedy, RefusalRemedy::InvalidGeneratedJson);
        assert!(mismatch.reason.to_string().contains("body is not preserved"));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native historical-lint migration scenario; focused empty-region and adoption cases remain interpreted"
    )]
    fn emptied_legacy_lints_can_migrate_even_when_the_old_checksum_differs() {
        for (legacy, replacement, body) in [
            (
                "anvil-workspace-lints",
                "anvil-workspace-rust-lints",
                "[workspace.lints.rust]\nsetting='warn'\n",
            ),
            ("anvil-lints", "anvil-rust-lints", "[lints.rust]\nsetting='warn'\n"),
        ] {
            let host = format!("# >>> anvil-managed: {legacy}\n \t\n# <<< anvil-managed: {legacy}\n");
            let mut manifest = Manifest::default();
            manifest.set_region("Cargo.toml", legacy, "different-original-checksum");
            let item = plan_managed_region(&manifest, Some(&host), request("Cargo.toml", replacement, body))
                .expect("empty legacy bodies explicitly permit regeneration");
            assert_eq!(item.decision, Decision::Write);
        }
    }

    /// The backstop with nothing retiring, which is every case but a migration.
    fn refusal(host_text: Option<&str>, request: ManagedRegionRequest<'_>) -> Option<String> {
        toml_introduction_refusal(host_text, request, &BTreeSet::new()).map(|refusal| refusal.reason)
    }

    /// The remedy the backstop chose, with nothing retiring.
    fn remedy(host_text: Option<&str>, request: ManagedRegionRequest<'_>) -> Option<RefusalRemedy> {
        toml_introduction_refusal(host_text, request, &BTreeSet::new()).map(|refusal| refusal.remedy)
    }

    /// The generic parse backstop sees every region that is staying.
    #[test]
    #[cfg_attr(
        miri,
        ignore = "native TOML parse-backstop policy; direct malformed-input and table scanning remain interpreted"
    )]
    fn a_duplicate_table_fails_the_parse_backstop() {
        let host = "# >>> anvil-managed: other\n[licenses]\nallow = [\"MIT\"]\n# <<< anvil-managed: other\n";
        let body = "[licenses]\nconfidence-threshold = 0.9\n";

        let verdict = refusal(Some(host), request("deny.toml", "r", body)).expect("two regions cannot both declare [licenses]");

        assert!(verdict.contains("unparsable as TOML"));
    }

    /// The same collision against a sibling this pass is *removing* is a
    /// migration, not a fault: the old region is blanked, so the splice is
    /// judged against the file as it will be left.
    #[test]
    #[cfg_attr(
        miri,
        ignore = "native replacement/retirement composition; direct region retirement and splicing remain interpreted"
    )]
    fn a_retiring_sibling_does_not_refuse_the_region_replacing_it() {
        let host = "# >>> anvil-managed: old\n[licenses]\nallow = [\"MIT\"]\n# <<< anvil-managed: old\n";
        let body = "[licenses]\nconfidence-threshold = 0.9\n";
        let retiring = BTreeSet::from(["old".to_owned()]);

        assert_eq!(
            toml_introduction_refusal(Some(host), request("deny.toml", "r", body), &retiring).map(|refusal| refusal.reason),
            None,
            "the region being removed must not block the one replacing it"
        );
    }

    /// Three faults produce one failing parse, and they do not have the same
    /// answer. Blaming the reader's hand-written table for a collision between
    /// two of anvil's own regions sends them to reconcile a file they did not
    /// write; blaming either for a host that was already broken sends them to
    /// look at the wrong line entirely.
    #[test]
    #[cfg_attr(
        miri,
        ignore = "native multi-cause diagnostic matrix repeats TOML planning; focused refusal and parser cases remain interpreted"
    )]
    fn the_remedy_names_the_fault_that_actually_produced_the_failure() {
        let body = "[licenses]\nconfidence-threshold = 0.9\n";

        // An array-of-tables is never adopted — TOML lets `[[licenses]]` repeat,
        // so dropping one would delete a genuine element — which leaves it as a
        // hand-written declaration the region genuinely collides with.
        let hand_written = "[[licenses]]\nallow = [\"MIT\"]\n";
        assert_eq!(
            remedy(Some(hand_written), request("deny.toml", "r", body)),
            Some(RefusalRemedy::HandWrittenTable),
            "the only other declaration is the repository's own"
        );

        let sibling = "# >>> anvil-managed: other\n[licenses]\nallow = [\"MIT\"]\n# <<< anvil-managed: other\n";
        assert_eq!(
            remedy(Some(sibling), request("deny.toml", "r", body)),
            Some(RefusalRemedy::BetweenManagedRegions),
            "masking the sibling leaves a file that parses, so nothing hand-written is involved"
        );

        // Already broken before anything is spliced: a hand-written `[licenses]`
        // beside a managed one. Splicing an unrelated `[advisories]` region
        // cannot be what broke it, and the reader must not be told to reconcile
        // a table that region never mentions.
        let already_broken = format!("{sibling}{hand_written}");
        assert_eq!(
            remedy(
                Some(&already_broken),
                request("deny.toml", "r", "[advisories]\nyanked = \"deny\"\n")
            ),
            Some(RefusalRemedy::HostAlreadyUnparsable),
            "a pre-existing fault is not the incoming region's doing"
        );
    }

    /// A region whose own markers cannot be read is diagnosed by the planner,
    /// which names the malformed marker. Answering here as well would report
    /// the same file twice, and the second report would blame TOML for what is
    /// really a broken sentinel.
    #[test]
    fn a_malformed_marker_is_left_to_the_planner() {
        let host = "# >>> anvil-managed: r\n[licenses]\nallow = [\"MIT\"]\n";
        let body = "[licenses]\nconfidence-threshold = 0.9\n";

        assert_eq!(
            refusal(Some(host), request("deny.toml", "r", body)),
            None,
            "an unreadable region is the planner's diagnosis, not this one's"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "native reconciliation/adoption policy")]
    fn a_missing_host_is_not_classified_as_already_unparsable() {
        assert_eq!(
            remedy(None, request("deny.toml", "r", "[invalid")),
            Some(RefusalRemedy::InvalidGeneratedToml)
        );
    }

    /// A dotted assignment declares its table just as a header does, so a
    /// sibling writing `[a]` beside a region writing `a.b = 1` is the same
    /// collision. Nothing enumerates table *headers* any more — the parser is
    /// asked, and it rejects declaring `a` twice.
    #[test]
    #[cfg_attr(
        miri,
        ignore = "native TOML collision policy; direct table scanning and byte-boundary tests remain interpreted"
    )]
    fn a_dotted_key_collides_with_a_siblings_header() {
        let host = "# >>> anvil-managed: other\nlints.rust.unsafe_code = \"deny\"\n# <<< anvil-managed: other\n";
        let body = "[lints]\nworkspace = true\n";

        let verdict = refusal(Some(host), request("Cargo.toml", "r", body)).expect("a dotted key declares the table too");

        assert!(verdict.contains("unparsable as TOML"));
    }

    /// Issue #148, end to end. A `deny.toml` whose `[advisories]` carries the
    /// repository's own accepted advisory used to receive a second
    /// `[advisories]` header — a file `cargo deny` cannot read, written to disk
    /// and recorded in the manifest before anything noticed, because the
    /// fixtures only ever asserted on fragments of its text.
    #[test]
    #[cfg_attr(
        miri,
        ignore = "native TOML composition round trip; direct table scanning and splicing remain interpreted"
    )]
    fn splicing_beside_a_hand_written_table_produces_parsable_toml() {
        let host = "[advisories]\n# waiting on upstream\nignore = [\"RUSTSEC-9999-0001\"]\n";
        let body = "[advisories]\nyanked = \"deny\"\nunmaintained = \"all\"\n";

        let item = plan_managed_region(
            &Manifest::default(),
            Some(host),
            request("deny.toml", "anvil-deny-advisories", body),
        )
        .unwrap();
        let spliced = item.spliced_host.as_deref().unwrap();

        let document = spliced
            .parse::<DocumentMut>()
            .unwrap_or_else(|error| panic!("spliced deny.toml must parse: {error}\n---\n{spliced}\n---"));
        assert_eq!(spliced.matches("[advisories]").count(), 1, "no duplicate header:\n{spliced}");
        // The kept entry has to stay an `[advisories]` setting: relocated under
        // the wrong header it is a different setting that cargo-deny ignores.
        assert_eq!(
            document["advisories"]["ignore"].as_array().unwrap().len(),
            1,
            "the accepted advisory is still an [advisories] entry:\n{spliced}"
        );
        assert_eq!(
            document["advisories"]["yanked"].as_str(),
            Some("deny"),
            "the managed keys are present"
        );
        assert!(
            spliced.contains("# waiting on upstream"),
            "the user's reasoning travels with it:\n{spliced}"
        );
    }

    /// A key both sides declare with different values has no safe output: TOML
    /// forbids repeating it, and choosing either value discards a decision
    /// somebody made. The run refuses the region and leaves the host alone.
    #[test]
    #[cfg_attr(miri, ignore = "native reconciliation/adoption policy")]
    fn a_conflicting_key_is_refused_rather_than_written() {
        let host = "[advisories]\nyanked = \"warn\"\n";
        let body = "[advisories]\nyanked = \"deny\"\n";

        let reason =
            refusal(Some(host), request("deny.toml", "anvil-deny-advisories", body)).expect("a disagreement over `yanked` must be refused");

        assert!(reason.contains("yanked"), "the refusal names the key: {reason}");
    }

    /// A hand-written setting the body does not declare, in a table the body
    /// does not open last, has nowhere to go: re-emitted after the region it
    /// becomes a setting of the body's trailing table. The run refuses the
    /// region and names both tables, so the user can see what would have moved
    /// where.
    #[test]
    #[cfg_attr(miri, ignore = "native reconciliation/adoption policy")]
    fn a_setting_that_would_change_table_is_refused_rather_than_written() {
        let host = "[Hunspell]\nlang = \"en_US\"\ntransform_regex = [\"^'\"]\n";
        let body = "[Hunspell]\nlang = \"en_US\"\n\n[Hunspell.quirks]\nallow_concatenation = true\n";

        let reason = refusal(Some(host), request("spellcheck.toml", "anvil-spellcheck", body))
            .expect("a setting that cannot keep its table must be refused");

        assert!(
            reason.contains("[Hunspell]") && reason.contains("[Hunspell.quirks]"),
            "the refusal names the table and where residue would land: {reason}"
        );
    }

    /// The refusal is a backstop, not a gate. An ordinary introduction — and an
    /// adoption that keeps residue — has to pass it, or onboarding stops for
    /// every repository that ever hand-wrote one of these tables.
    #[test]
    #[cfg_attr(
        miri,
        ignore = "native adoption/refusal policy; direct table scanning and byte-boundary tests remain interpreted"
    )]
    fn an_adoptable_host_is_not_refused() {
        let host = "[advisories]\nignore = [\"RUSTSEC-9999-0001\"]\n";
        let body = "[advisories]\nyanked = \"deny\"\n";

        assert_eq!(refusal(Some(host), request("deny.toml", "anvil-deny-advisories", body)), None);
        assert_eq!(refusal(None, request("deny.toml", "anvil-deny-advisories", body)), None);
        assert_eq!(refusal(Some("recipe:\n"), request("Justfile", "r", "body\n")), None);
    }

    /// A region already on disk beside a hand-written copy of its own table is
    /// the duplicate-header file adoption exists to repair — so an update
    /// repairs it rather than walking past it. The host below does not parse as
    /// written: two `[advisories]` headers. Adoption masks the region, sees the
    /// hand-written copy, and takes it over.
    #[test]
    #[cfg_attr(
        miri,
        ignore = "native adoption/repair scenario repeatedly parses TOML; focused adoption and byte-boundary tests remain interpreted"
    )]
    fn an_existing_region_beside_a_hand_written_copy_is_repaired() {
        let host = "# >>> anvil-managed: r\n[advisories]\nyanked = \"warn\"\n# <<< anvil-managed: r\n\n[advisories]\nignore = []\n";
        assert!(host.parse::<DocumentMut>().is_err(), "the host starts out broken");

        let request = request("deny.toml", "r", "[advisories]\nyanked = \"deny\"\n");
        assert_eq!(refusal(Some(host), request), None, "repairable, not refused");

        let mut manifest = Manifest::default();
        manifest.set_region("deny.toml", "r", checksum_str("[advisories]\nyanked = \"warn\"\n"));
        let item = plan_managed_region(&manifest, Some(host), request).unwrap();
        let spliced = item.spliced_host.as_deref().expect("the region is written");

        let document = spliced
            .parse::<DocumentMut>()
            .unwrap_or_else(|error| panic!("the repaired host must parse: {error}\n---\n{spliced}\n---"));
        assert_eq!(spliced.matches("[advisories]").count(), 1, "one header survives:\n{spliced}");
        assert!(
            document["advisories"]["ignore"].as_array().is_some(),
            "and the hand-written entry is kept:\n{spliced}"
        );
    }

    /// A new independent table gets its own region, preserving the older one.
    #[test]
    #[cfg_attr(
        miri,
        ignore = "native adoption/repair scenario repeatedly parses TOML; focused adoption and byte-boundary tests remain interpreted"
    )]
    fn a_new_table_region_adopts_the_hand_written_copy() {
        let host = "\
[licenses]
unused-allowed-license = \"allow\"

# >>> anvil-managed: r
[advisories]
yanked = \"deny\"
# <<< anvil-managed: r
";
        assert!(host.parse::<DocumentMut>().is_ok(), "the host is valid before the bump");

        let old_body = "[advisories]\nyanked = \"deny\"\n";
        let new_body = "[licenses]\nallow = [\"MIT\"]\n";
        let mut manifest = Manifest::default();
        manifest.set_region("deny.toml", "r", checksum_str(old_body));

        let request = request("deny.toml", "licenses", new_body);
        assert_eq!(refusal(Some(host), request), None, "adoption resolves it");

        let item = plan_managed_region(&manifest, Some(host), request).unwrap();
        assert_eq!(item.decision, Decision::Write);
        let spliced = item.spliced_host.as_deref().expect("the region is written");

        let document = spliced
            .parse::<DocumentMut>()
            .unwrap_or_else(|error| panic!("the updated host must parse: {error}\n---\n{spliced}\n---"));
        assert_eq!(spliced.matches("[licenses]").count(), 1, "no duplicate header:\n{spliced}");
        assert_eq!(
            document["licenses"]["unused-allowed-license"].as_str(),
            Some("allow"),
            "the user's own setting is never dropped, and still configures `[licenses]`:\n{spliced}"
        );
        assert!(document["licenses"]["allow"].as_array().is_some(), "alongside the managed keys");
        assert_eq!(
            find_region(spliced, "r", CommentSyntax::Hash).unwrap().unwrap().body_str(),
            old_body
        );
    }

    /// Adoption on the update path does not reach for anything it did not
    /// reach for before: with nothing hand-written outside a region, every
    /// table the body declares is already the region's own and invisible behind
    /// the mask, so an ordinary template bump is byte-identical to what it was.
    #[test]
    #[cfg_attr(miri, ignore = "native reconciliation/adoption policy")]
    fn an_ordinary_update_is_untouched_by_adoption() {
        let host = "# >>> anvil-managed: r\n[advisories]\nyanked = \"warn\"\n# <<< anvil-managed: r\n";
        let new_body = "[advisories]\nyanked = \"deny\"\n";
        let mut manifest = Manifest::default();
        manifest.set_region("deny.toml", "r", checksum_str("[advisories]\nyanked = \"warn\"\n"));

        let item = plan_managed_region(&manifest, Some(host), request("deny.toml", "r", new_body)).unwrap();

        assert_eq!(item.decision, Decision::Write);
        assert_eq!(
            item.spliced_host.as_deref(),
            Some("# >>> anvil-managed: r\n[advisories]\nyanked = \"deny\"\n# <<< anvil-managed: r\n"),
            "the region is replaced in place, with nothing relocated"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "native reconciliation/adoption policy")]
    fn xml_regions_keep_the_existing_drift_and_reconciliation_contract() {
        let old_body = "  <Project Include=\"old.proj\" />\n";
        let new_body = "  <Project Include=\"new.proj\" />\n";
        let host = format!(
            "<Project>\n  <ItemGroup Label=\"before\" />\n<!-- >>> anvil-managed: r -->\n{old_body}<!-- <<< anvil-managed: r -->\n  <Target Name=\"after\" />\n</Project>\n"
        );
        let request = ManagedRegionRequest::at_end("dirs.proj", "r", new_body, CommentSyntax::Xml);
        let mut manifest = Manifest::default();
        manifest.set_region("dirs.proj", "r", checksum_str(old_body));

        let item = plan_managed_region(&manifest, Some(&host), request).unwrap();
        assert_eq!(item.decision, Decision::Write);
        assert_eq!(
            item.spliced_host.as_deref(),
            Some(concat!(
                "<Project>\n",
                "  <ItemGroup Label=\"before\" />\n",
                "<!-- >>> anvil-managed: r -->\n",
                "  <Project Include=\"new.proj\" />\n",
                "<!-- <<< anvil-managed: r -->\n",
                "  <Target Name=\"after\" />\n",
                "</Project>\n",
            ))
        );

        let edited = host.replace("old.proj", "user.proj");
        let refusal = plan_managed_region(&manifest, Some(&edited), request).unwrap_err();
        assert_eq!(refusal.remedy, RefusalRemedy::EditedRegion);
        assert_eq!(
            refusal.reason.to_string(),
            "the managed region contains edits that do not match its last render or the current template. \
             Restore its generated content, or empty its body to regenerate it; keep user settings outside the sentinels"
        );
    }

    /// An update whose body disagrees with a hand-written value still has no
    /// safe output, so it refuses exactly as an introduction does — and the
    /// remedy the diagnostic names is one the user can actually carry out.
    #[test]
    #[cfg_attr(
        miri,
        ignore = "native TOML conflict policy; focused conflict detection and byte-boundary tests remain interpreted"
    )]
    fn an_update_that_conflicts_with_a_hand_written_value_is_refused() {
        let host =
            "[licenses]\nconfidence-threshold = 0.8\n\n# >>> anvil-managed: r\n[advisories]\nyanked = \"deny\"\n# <<< anvil-managed: r\n";
        let new_body = "[licenses]\nconfidence-threshold = 0.93\n";

        let reason = refusal(Some(host), request("deny.toml", "licenses", new_body))
            .expect("a disagreement over `confidence-threshold` must be refused");

        assert!(reason.contains("confidence-threshold"), "the refusal names the key: {reason}");
    }

    #[test]
    fn missing_host_writes_new_file() {
        let item = plan_managed_region(&Manifest::default(), None, request("Justfile", "r", "body line\n")).unwrap();
        assert_eq!(item.decision, Decision::Write);
        let spliced = item.spliced_host.as_deref().unwrap();
        assert!(spliced.contains("# >>> anvil-managed: r"));
        assert!(spliced.contains("body line"));
    }

    #[test]
    fn existing_host_without_region_appends_region() {
        let item = plan_managed_region(&Manifest::default(), Some("user content\n"), request("Justfile", "r", "body\n")).unwrap();
        assert_eq!(item.decision, Decision::Write);
        let spliced = item.spliced_host.as_deref().unwrap();
        assert!(spliced.starts_with("user content\n"));
        assert!(spliced.contains("# >>> anvil-managed: r"));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native ordinary-region planning scenario; direct TOML string and marker boundaries remain interpreted"
    )]
    fn review_ordinary_toml_write_preserves_marker_string_data() {
        let host = "message = '''\n# >>> anvil-managed: r\nrepository data\n# <<< anvil-managed: r\n'''\n";
        let body = "enabled = true\n";
        assert_eq!(
            toml_introduction_refusal(Some(host), request("config.toml", "r", body), &BTreeSet::new()),
            None
        );
        let item = plan_managed_region(&Manifest::default(), Some(host), request("config.toml", "r", body)).unwrap();
        assert_eq!(item.decision, Decision::Write);
        assert_eq!(
            item.spliced_host.as_deref(),
            Some(format!("{host}\n# >>> anvil-managed: r\n{body}# <<< anvil-managed: r\n").as_str())
        );
    }

    #[cfg_attr(
        miri,
        ignore = "native and cargo-careful retain the exhaustive TOML adoption matrix; focused adoption tests preserve Miri coverage"
    )]
    #[test]
    fn review_ordinary_toml_adoption_preserves_residue_and_generated_marker_data() {
        for newline in ["\n", "\r\n"] {
            for quote in ["'''", "\"\"\""] {
                let data = format!("message = {quote}\n# >>> anvil-managed: r\nrepository data\n# <<< anvil-managed: r\n{quote}\n")
                    .replace('\n', newline);
                let residue =
                    format!("note = {quote}\n# >>> anvil-managed: orphan\nrepository residue\n# <<< anvil-managed: orphan\n{quote}\n")
                        .replace('\n', newline);
                let generated = format!(
                    "[settings]\nenabled = true\ngenerated = {quote}\n# >>> anvil-managed: r\ngenerated data\n# <<< anvil-managed: r\n{quote}\n"
                );
                let host = format!("{data}{newline}[settings]{newline}enabled = true{newline}{residue}");
                assert_eq!(
                    toml_introduction_refusal(Some(&host), request("config.toml", "r", &generated), &BTreeSet::new()),
                    None
                );
                let item = plan_managed_region(&Manifest::default(), Some(&host), request("config.toml", "r", &generated)).unwrap();
                assert_eq!(item.decision, Decision::Write);
                let expected = format!(
                    "{data}{newline}# >>> anvil-managed: r{newline}{}# <<< anvil-managed: r{newline}{residue}",
                    generated.replace('\n', newline)
                );
                assert_eq!(item.spliced_host, Some(expected.clone()));
                let document = expected.parse::<DocumentMut>().unwrap();
                assert_eq!(document["settings"]["enabled"].as_bool(), Some(true));
                assert_eq!(
                    document["settings"]["generated"].as_str(),
                    Some(format!("# >>> anvil-managed: r{newline}generated data{newline}# <<< anvil-managed: r{newline}").as_str())
                );
                assert_eq!(
                    document["settings"]["note"].as_str(),
                    Some(
                        format!("# >>> anvil-managed: orphan{newline}repository residue{newline}# <<< anvil-managed: orphan{newline}")
                            .as_str()
                    )
                );
                let mut manifest = Manifest::default();
                manifest.set_region("config.toml", "r", checksum_str(&generated.replace('\n', newline)));
                let rerun = plan_managed_region(&manifest, Some(&expected), request("config.toml", "r", &generated)).unwrap();
                assert_eq!(rerun.decision, Decision::InSync);
                assert_eq!(rerun.spliced_host, None);
            }
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native ordinary-region planning scenario; direct TOML string and marker boundaries remain interpreted"
    )]
    fn review_ordinary_toml_start_update_uses_real_boundary() {
        let data = "message = '''\n# >>> anvil-managed: r\nrepository data\n# <<< anvil-managed: r\n'''\n";
        let old = "enabled = false\n";
        let host = format!("{data}\n# >>> anvil-managed: r\n{old}# <<< anvil-managed: r\n");
        let body = "enabled = true\n";
        let mut manifest = Manifest::default();
        manifest.set_region("config.toml", "r", checksum_str(old));
        let request = ManagedRegionRequest {
            placement: RegionPlacement::Start,
            ..request("config.toml", "r", body)
        };
        let item = plan_managed_region(&manifest, Some(&host), request).unwrap();
        assert_eq!(item.decision, Decision::Write);
        let expected = format!("# >>> anvil-managed: r\n{body}# <<< anvil-managed: r\n\n{data}");
        assert_eq!(item.spliced_host, Some(expected.clone()));
        assert_eq!(toml_introduction_refusal(Some(&host), request, &BTreeSet::new()), None);
        manifest.set_region("config.toml", "r", checksum_str(body));
        assert_eq!(
            plan_managed_region(&manifest, Some(&expected), request).unwrap().decision,
            Decision::InSync
        );
    }

    #[test]
    fn review_non_toml_marker_lookup_stays_lexical() {
        for (syntax, prefix) in [(CommentSyntax::Hash, "#"), (CommentSyntax::SlashSlash, "//")] {
            let host = format!("message = '''\n{prefix} >>> anvil-managed: r\n\n{prefix} <<< anvil-managed: r\n'''\n");
            let body = "repository-independent generated text\n";
            let item = plan_managed_region(
                &Manifest::default(),
                Some(&host),
                ManagedRegionRequest::at_end("config.txt", "r", body, syntax),
            )
            .unwrap();
            assert_eq!(item.decision, Decision::Write);
            assert_eq!(
                item.spliced_host,
                Some(format!(
                    "message = '''\n{prefix} >>> anvil-managed: r\n{body}{prefix} <<< anvil-managed: r\n'''\n"
                ))
            );
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "native reconciliation/adoption policy")]
    fn review_ordinary_toml_actual_malformed_markers_still_refuse() {
        for host in [
            "message = '''\n# >>> anvil-managed: r\n# <<< anvil-managed: r\n'''\n# >>> anvil-managed: r\n",
            "# >>> anvil-managed: r\n# >>> anvil-managed: r\n# <<< anvil-managed: r\n",
            "# <<< anvil-managed: r\n",
        ] {
            let error = plan_managed_region(&Manifest::default(), Some(host), request("config.toml", "r", "enabled = true\n")).unwrap_err();
            assert_eq!(error.remedy, RefusalRemedy::MalformedMarkers);
            assert_eq!(
                toml_introduction_refusal(Some(host), request("config.toml", "r", "enabled = true\n"), &BTreeSet::new()),
                None
            );
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native neighbor/legacy adoption matrix repeats TOML planning; focused ownership and marker scanners remain interpreted"
    )]
    fn review_ordinary_toml_adoption_protects_real_neighbor_and_false_legacy() {
        let data = "note = '''\n# >>> anvil-managed: r\nrepository note\n# <<< anvil-managed: r\n'''\n";
        let neighbor = format!("# >>> anvil-managed: other\n[other]\n{data}# <<< anvil-managed: other\n");
        let host = format!("[settings]\nenabled = true\nkeep = 17\n\n{neighbor}");
        let body = "[settings]\nenabled = true\n";
        let item = plan_managed_region(&Manifest::default(), Some(&host), request("config.toml", "r", body)).unwrap();
        let expected = format!("{neighbor}\n# >>> anvil-managed: r\n{body}# <<< anvil-managed: r\nkeep = 17\n");
        assert_eq!(item.spliced_host, Some(expected));

        let fake_legacy = "description = '''\n# >>> anvil-managed: anvil-lints\n[lints]\n# <<< anvil-managed: anvil-lints\n'''\n";
        let body = "[lints.rust]\nunsafe_code = \"deny\"\n";
        let item = plan_managed_region(
            &Manifest::default(),
            Some(fake_legacy),
            request("Cargo.toml", "anvil-rust-lints", body),
        )
        .unwrap();
        assert_eq!(
            item.spliced_host,
            Some(format!(
                "{fake_legacy}\n# >>> anvil-managed: anvil-rust-lints\n{body}# <<< anvil-managed: anvil-rust-lints\n"
            ))
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native newline/residue/idempotence matrix repeats TOML planning; direct CRLF insertion and removal remain interpreted"
    )]
    fn adoption_keeps_the_original_line_ending_when_it_removes_the_whole_host() {
        for newline in ["\n", "\r\n"] {
            for residue in ["", "ignore = []"] {
                let host = format!("[advisories]{newline}yanked = \"deny\"{newline}{residue}{newline}");
                let body = "[advisories]\nyanked = \"deny\"\n";
                let item = plan_managed_region(&Manifest::default(), Some(&host), request("deny.toml", "r", body)).unwrap();
                let spliced = item.spliced_host.as_deref().unwrap();
                let expected = format!(
                    "# >>> anvil-managed: r{newline}[advisories]{newline}yanked = \"deny\"{newline}# <<< anvil-managed: r{newline}"
                );
                let expected = if residue.is_empty() {
                    expected
                } else {
                    format!("{expected}{residue}{newline}")
                };
                assert_eq!(spliced, expected);
                let document = spliced.parse::<DocumentMut>().unwrap();
                assert_eq!(document["advisories"]["yanked"].as_str(), Some("deny"));
                if !residue.is_empty() {
                    assert!(document["advisories"]["ignore"].is_array());
                }

                let mut manifest = Manifest::default();
                manifest.set_region("deny.toml", "r", checksum_str(body));
                let repeated = plan_managed_region(&manifest, Some(spliced), request("deny.toml", "r", body)).unwrap();
                assert_eq!(repeated.decision, Decision::InSync);
            }
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "native reconciliation/adoption policy")]
    fn crlf_region_updates_keep_normalized_checksum_decisions() {
        let old_body = "old\n";
        let host = "# user\r\n\r\n# >>> anvil-managed: r\r\nold\r\n# <<< anvil-managed: r\r\n";
        for last_body in [old_body, "old\r\n"] {
            let mut manifest = Manifest::default();
            manifest.set_region("Justfile", "r", checksum_str(last_body));
            let item = plan_managed_region(&manifest, Some(host), request("Justfile", "r", "new\n")).unwrap();
            assert_eq!(item.decision, Decision::Write);
            assert_eq!(
                item.spliced_host.as_deref().unwrap(),
                "# user\r\n\r\n# >>> anvil-managed: r\r\nnew\r\n# <<< anvil-managed: r\r\n"
            );
        }
    }

    #[test]
    fn adopting_an_unterminated_crlf_host_keeps_the_relocated_entry_crlf() {
        let host = "[advisories]\r\nignore = []";
        let item = plan_managed_region(
            &Manifest::default(),
            Some(host),
            request("deny.toml", "r", "[advisories]\nyanked = \"deny\"\n"),
        )
        .unwrap();
        assert_eq!(
            item.spliced_host.as_deref().unwrap(),
            "# >>> anvil-managed: r\r\n[advisories]\r\nyanked = \"deny\"\r\n# <<< anvil-managed: r\r\nignore = []\r\n"
        );
    }

    /// A member manifest that already declares `[lints] workspace = true` by
    /// hand must not gain a second `[lints]` table when the managed region is
    /// first introduced. TOML rejects a duplicate table outright, so appending
    /// blindly does not merely produce redundant text — it makes the manifest
    /// unparseable and takes the whole workspace down with it.
    #[test]
    #[cfg_attr(miri, ignore = "native reconciliation/adoption policy")]
    fn an_unmanaged_lints_table_is_adopted_rather_than_duplicated() {
        let host = "[package]\nname = \"demo\"\n\n[lints]\nworkspace = true\n";
        let item = plan_managed_region(
            &Manifest::default(),
            Some(host),
            request("crates/demo/Cargo.toml", "anvil-lints", "[lints]\nworkspace = true\n"),
        )
        .unwrap();

        let spliced = item.spliced_host.as_deref().unwrap();
        assert_eq!(
            spliced.matches("\n[lints]").count() + usize::from(spliced.starts_with("[lints]")),
            1,
            "exactly one [lints] table survives:\n{spliced}"
        );
        assert!(
            spliced.contains("# >>> anvil-managed: anvil-lints"),
            "the surviving table is the managed one"
        );
        assert!(spliced.contains("[package]"), "unrelated content is preserved");
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native TOML adoption scenario; direct table scanning and comment boundaries remain interpreted"
    )]
    fn a_table_header_with_a_trailing_comment_is_adopted() {
        let host = "[package]\nname = \"demo\"\n\n[lints] # configured by hand\nworkspace = true\n";
        let item = plan_managed_region(
            &Manifest::default(),
            Some(host),
            request("crates/demo/Cargo.toml", "anvil-lints", "[lints]\nworkspace = true\n"),
        )
        .unwrap();

        let spliced = item.spliced_host.as_deref().unwrap();
        assert_eq!(
            spliced.matches("[lints]").count(),
            1,
            "exactly one [lints] table survives:\n{spliced}"
        );
        assert!(
            !spliced.contains("configured by hand"),
            "the adopted table's comment is removed:\n{spliced}"
        );
    }

    /// Adoption must drop the duplicated table and nothing else: a table that
    /// merely follows the adopted one is unrelated and must survive intact.
    #[test]
    #[cfg_attr(
        miri,
        ignore = "native TOML adoption scenario; direct table scanning and byte-boundary tests remain interpreted"
    )]
    fn adoption_stops_at_the_next_table_header() {
        let host = "[package]\nname = \"demo\"\n\n[lints]\nworkspace = true\n\n[dependencies]\nserde = \"1\"\n";
        let item = plan_managed_region(
            &Manifest::default(),
            Some(host),
            request("crates/demo/Cargo.toml", "anvil-lints", "[lints]\nworkspace = true\n"),
        )
        .unwrap();

        let spliced = item.spliced_host.as_deref().unwrap();
        assert!(spliced.contains("[dependencies]"), "the following table survives:\n{spliced}");
        assert!(spliced.contains("serde = \"1\""), "its keys survive too:\n{spliced}");
        assert_eq!(spliced.matches("\n[lints]").count(), 1, "still exactly one [lints]:\n{spliced}");
    }

    /// A non-TOML host is untouched by adoption — a bracketed line in a
    /// Justfile or YAML file is not a table header and must not be dropped.
    /// The fixture is deliberately one that adoption *would* claim in a TOML
    /// host: the bracketed block matches the body exactly, so only the
    /// host-type restriction keeps it, and weakening that restriction fails
    /// this test rather than passing it by accident.
    #[test]
    #[cfg_attr(miri, ignore = "native reconciliation/adoption policy")]
    fn a_non_toml_host_is_not_subject_to_table_adoption() {
        let host = "[recipe]\ncommand = \"cargo test\"\n";
        let item = plan_managed_region(&Manifest::default(), Some(host), request("Justfile", "r", host)).unwrap();

        let spliced = item.spliced_host.as_deref().unwrap();
        assert_eq!(
            spliced,
            "[recipe]\ncommand = \"cargo test\"\n\n# >>> anvil-managed: r\n[recipe]\ncommand = \"cargo test\"\n# <<< anvil-managed: r\n"
        );
    }

    /// The limit on adoption, and the more important half of it: a hand-written
    /// entry the managed body does not declare is configuration, not a
    /// duplicate. It is never deleted — it is kept as residue and re-emitted
    /// inside the table the region opens, which is where it was written.
    #[test]
    #[cfg_attr(miri, ignore = "native reconciliation/adoption policy")]
    fn a_hand_written_entry_is_never_dropped() {
        let host = "[advisories]\nignore = [\"RUSTSEC-9999-0001\"]\n";
        let item = plan_managed_region(
            &Manifest::default(),
            Some(host),
            request("deny.toml", "anvil-deny-advisories", "[advisories]\nyanked = \"deny\"\n"),
        )
        .unwrap();

        let spliced = item.spliced_host.as_deref().unwrap();
        assert!(spliced.contains("RUSTSEC-9999-0001"), "user-authored keys survive:\n{spliced}");
    }

    #[test]
    #[cfg_attr(miri, ignore = "native reconciliation/adoption policy")]
    fn start_placement_moves_an_in_sync_body_at_the_end() {
        let body = "trip_wire_patterns = []\n";
        let host = "[git]\nremote_branch = \"origin/main\"\n\n# >>> anvil-managed: r\ntrip_wire_patterns = []\n# <<< anvil-managed: r\n";
        let mut manifest = Manifest::default();
        // The stale recorded checksum makes placement, rather than checksum
        // equality, prove that a current generated body can be moved safely.
        manifest.set_region("delta.toml", "r", "sha256:stale");

        let item = plan_managed_region(
            &manifest,
            Some(host),
            ManagedRegionRequest {
                placement: RegionPlacement::Start,
                ..request("delta.toml", "r", body)
            },
        )
        .unwrap();

        assert_eq!(item.decision, Decision::Write);
        assert!(item.spliced_host.as_deref().unwrap().starts_with("# >>> anvil-managed: r"));
    }

    #[test]
    fn explicit_newline_overrides_the_host_newline() {
        let item = plan_managed_region(
            &Manifest::default(),
            Some("user content\n"),
            ManagedRegionRequest {
                newline: Some("\r\n"),
                ..request("Justfile", "r", "body\n")
            },
        )
        .unwrap();

        assert_eq!(
            item.spliced_host.as_deref(),
            Some("user content\n\r\n# >>> anvil-managed: r\r\nbody\r\n# <<< anvil-managed: r\r\n")
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "native reconciliation/adoption policy")]
    fn start_placement_updates_an_untouched_legacy_region_at_the_start() {
        let old_body = "[delta]\nroot-files = [\"Cargo.toml\"]\n";
        let new_body = "trip_wire_patterns = [\"Cargo.toml\"]\n";
        let host = format!("# >>> anvil-managed: r\n{old_body}# <<< anvil-managed: r\n");
        let mut manifest = Manifest::default();
        manifest.set_region("delta.toml", "r", checksum_str(old_body));

        let item = plan_managed_region(
            &manifest,
            Some(&host),
            ManagedRegionRequest {
                placement: RegionPlacement::Start,
                ..request("delta.toml", "r", new_body)
            },
        )
        .unwrap();

        assert_eq!(item.decision, Decision::Write);
        assert!(item.spliced_host.as_deref().unwrap().contains("trip_wire_patterns"));
    }

    #[test]
    fn matching_region_is_in_sync() {
        let host = "before\n\
                    # >>> anvil-managed: r\n\
                    body\n\
                    # <<< anvil-managed: r\n\
                    after\n";
        let item = plan_managed_region(&Manifest::default(), Some(host), request("Justfile", "r", "body\n")).unwrap();
        assert_eq!(item.decision, Decision::InSync);
    }

    #[test]
    #[cfg_attr(miri, ignore = "native reconciliation/adoption policy")]
    fn user_modified_is_refused_when_template_changed() {
        let host = "# >>> anvil-managed: r\nuser body\n# <<< anvil-managed: r\n";
        let mut manifest = Manifest::default();
        manifest.set_region("Justfile", "r", checksum_str("old body\n"));
        let refusal = plan_managed_region(&manifest, Some(host), request("Justfile", "r", "new body\n")).unwrap_err();
        assert_eq!(refusal.remedy, RefusalRemedy::EditedRegion);
    }

    /// A case-only rename of the host must not make a clean generated body
    /// look edited. `push_region_at` resolves the host to its on-disk
    /// spelling, so an exact lock lookup misses the entry a rename left behind
    /// under the old casing; `last_rendered` then reads as `None` and the
    /// strict check refuses an untouched region, every run, until someone
    /// empties it by hand. The retirement path already looks it up
    /// case-insensitively -- this is its live-region counterpart.
    #[test]
    #[cfg_attr(miri, ignore = "native reconciliation/adoption policy")]
    fn a_case_only_host_rename_does_not_make_a_clean_region_look_edited() {
        let generated = "old body\n";
        let host = format!("# >>> anvil-managed: r\n{generated}# <<< anvil-managed: r\n");
        let mut manifest = Manifest::default();
        // The lock recorded the pre-rename spelling; disk now says `deny.toml`.
        manifest.set_region("Deny.toml", "r", checksum_str(generated));

        let item = plan_managed_region(&manifest, Some(&host), request("deny.toml", "r", "new body\n"))
            .unwrap_or_else(|refusal| panic!("an untouched generated body is not an edit: {}", refusal.reason));

        assert_eq!(item.decision, Decision::Write, "the template change is simply applied");
    }

    /// The id, unlike the host, never travels through the filesystem, so two
    /// ids differing only in case are two different regions and must not be
    /// conflated by the lookup above.
    #[test]
    #[cfg_attr(miri, ignore = "native reconciliation/adoption policy")]
    fn a_case_only_id_difference_is_still_a_different_region() {
        let host = "# >>> anvil-managed: r\nuser body\n# <<< anvil-managed: r\n";
        let mut manifest = Manifest::default();
        manifest.set_region("Justfile", "R", checksum_str("user body\n"));

        let refusal = plan_managed_region(&manifest, Some(host), request("Justfile", "r", "new body\n")).unwrap_err();

        assert_eq!(refusal.remedy, RefusalRemedy::EditedRegion);
    }

    /// Markers that cannot be paired are their own fault with their own
    /// remedy: the reader must not be sent looking for a table collision.
    #[test]
    fn an_unpaired_marker_is_classified_as_a_marker_fault() {
        let host = "# >>> anvil-managed: r\nbody\n";

        let refusal = plan_managed_region(&Manifest::default(), Some(host), request("Justfile", "r", "body\n")).unwrap_err();

        assert_eq!(refusal.remedy, RefusalRemedy::MalformedMarkers);
    }

    #[test]
    fn splice_propagates_an_unpaired_marker_error() {
        let refusal = splice(
            HostScanner::Lines,
            Some("# >>> anvil-managed: r\nbody\n"),
            request("Justfile", "r", "new body\n"),
        )
        .expect_err("an unpaired marker must be returned as a planning refusal");

        assert_eq!(refusal.remedy, RefusalRemedy::MalformedMarkers);
    }

    #[test]
    #[cfg_attr(miri, ignore = "native reconciliation/adoption policy")]
    fn an_unpaired_legacy_marker_is_classified_as_a_marker_fault() {
        let host = "# >>> anvil-managed: anvil-workspace-lints\nbody\n";

        let refusal = plan_managed_region(
            &Manifest::default(),
            Some(host),
            request("Cargo.toml", "anvil-workspace-rust-lints", "[workspace.lints.rust]\n"),
        )
        .unwrap_err();

        assert_eq!(refusal.remedy, RefusalRemedy::MalformedMarkers);
    }

    #[test]
    #[cfg_attr(miri, ignore = "native reconciliation/adoption policy")]
    fn user_modified_is_refused_when_template_unchanged() {
        let host = "# >>> anvil-managed: r\nuser body\n# <<< anvil-managed: r\n";
        let mut manifest = Manifest::default();
        manifest.set_region("Justfile", "r", checksum_str("body\n"));
        plan_managed_region(&manifest, Some(host), request("Justfile", "r", "body\n")).unwrap_err();
    }

    #[test]
    #[cfg_attr(miri, ignore = "native reconciliation/adoption policy")]
    fn empty_region_is_regenerated_when_template_unchanged() {
        let host = "# >>> anvil-managed: r\n# <<< anvil-managed: r\n";
        let mut manifest = Manifest::default();
        manifest.set_region("Justfile", "r", checksum_str("body\n"));
        let item = plan_managed_region(&manifest, Some(host), request("Justfile", "r", "body\n")).unwrap();
        assert_eq!(item.decision, Decision::Write);
    }

    #[test]
    #[cfg_attr(miri, ignore = "native reconciliation/adoption policy")]
    fn empty_region_is_regenerated_with_new_template() {
        let host = "# >>> anvil-managed: r\n# <<< anvil-managed: r\n";
        let mut manifest = Manifest::default();
        manifest.set_region("Justfile", "r", checksum_str("old\n"));
        let item = plan_managed_region(&manifest, Some(host), request("Justfile", "r", "new\n")).unwrap();
        assert_eq!(item.decision, Decision::Write);
    }

    /// The counterpart to the introduction case, and once the reverse of it:
    /// this asserted that an existing region left a hand-written `[lints]`
    /// exactly where it was, which — with the body declaring `[lints]` too —
    /// is a `Cargo.toml` carrying two `[lints]` headers, i.e. one TOML rejects
    /// and cargo cannot read. Adoption now runs here too, so the hand-written
    /// copy is taken over instead. Its lone entry is one the body declares
    /// identically, so it is covered and simply dropped.
    #[test]
    #[cfg_attr(
        miri,
        ignore = "native TOML adoption scenario; direct table scanning and byte-boundary tests remain interpreted"
    )]
    fn an_existing_region_adopts_a_hand_written_table_its_body_declares() {
        let host = "[lints]\nworkspace = true\n\n# >>> anvil-managed: r\nold = true\n# <<< anvil-managed: r\n";
        let mut manifest = Manifest::default();
        manifest.set_region("Cargo.toml", "r", checksum_str("old = true\n"));

        let item = plan_managed_region(&manifest, Some(host), request("Cargo.toml", "r", "[lints]\nworkspace = true\n")).unwrap();

        assert_eq!(item.decision, Decision::Write);
        let spliced = item.spliced_host.as_deref().unwrap();
        spliced
            .parse::<DocumentMut>()
            .unwrap_or_else(|error| panic!("the updated manifest must parse: {error}\n---\n{spliced}\n---"));
        assert_eq!(spliced.matches("[lints]").count(), 1, "no duplicate header:\n{spliced}");
        assert!(spliced.contains("workspace = true"), "the setting survives:\n{spliced}");
    }

    #[test]
    fn composes_onto_existing_region_in_host_text() {
        // A second region planned against host text that already carries a
        // first region must preserve the first and append the second —
        // this is the in-memory composition that lets several regions
        // share one host file (e.g. the sections of deny.toml).
        let host = "# >>> anvil-managed: a\nbody-a\n# <<< anvil-managed: a\n";
        let item = plan_managed_region(&Manifest::default(), Some(host), request("deny.toml", "b", "body-b\n")).unwrap();
        assert_eq!(item.decision, Decision::Write);
        let spliced = item.spliced_host.as_deref().unwrap();
        assert!(spliced.contains("anvil-managed: a"), "first region preserved");
        assert!(spliced.contains("body-a"), "first region body preserved");
        assert!(spliced.contains("anvil-managed: b"), "second region appended");
        assert!(spliced.contains("body-b"), "second region body appended");
    }
}
