// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Promote or clean hints under the workspace lock. Only an explicit command-line
//! destination can authorize publication outside that workspace.

use std::io::Write;

use camino::{Utf8Path, Utf8PathBuf};

use super::cli::HintsArgs;
use super::dispatch::EXIT_OK;
use super::host::Host;
use crate::commands::{FeatureArgs, RunArgs};
use crate::config::Config;
use crate::discover::{Hints, Promotion, RunRecord, hints_path, load_metadata};
use crate::report::{Styler, encode_controls, quantity};

fn destination(root: &Utf8Path, output: Option<&Utf8Path>, explicit: bool) -> crate::Result<Utf8PathBuf> {
    let path = output.map_or_else(|| hints_path(root), |path| root.join(path));
    if explicit {
        return Ok(path);
    }
    crate::paths::require_within(&path, root, "the hints output").map_err(crate::error::Error::usage)
}

/// Refuse repository redirects before the campaign takes its first lock.
/// Promotion resolves the destination again after the campaign finishes.
pub(super) fn validate_automatic_output(args: &RunArgs) -> crate::Result<()> {
    let root = if args.resume_testing {
        crate::exec::locate_testing_state(&args.select.dir, args.measure.cache_dir.as_deref())?.0
    } else {
        load_metadata(&args.select.dir, &args.select.features)?.workspace_root
    };
    destination(&root, args.hints_output.as_deref(), false)?;
    Ok(())
}

fn cleanup<H: Host>(host: &mut H, args: &HintsArgs, selected: &Utf8Path, styler: Styler) -> crate::Result<i32> {
    let metadata = load_metadata(selected, &FeatureArgs::default())?;
    let root = crate::paths::physical(&metadata.workspace_root)?;
    let config = Config::load(selected)?;
    let path = destination(
        &root,
        args.output.as_deref().or(config.hints_output.as_deref()),
        args.output.is_some(),
    )?;
    let _lock = crate::exec::claim_workspace(&root)?;
    let Some((existing, generation)) = Hints::load_for_cleanup(&path)? else {
        writeln!(
            host.error(),
            "{} nothing to clean: `{}` does not exist",
            styler.verb("Finished"),
            encode_controls(path.as_str())
        )?;
        return Ok(EXIT_OK);
    };

    // Hints have no configuration provenance. A replacement from any member can
    // still be live even when the member running cleanup does not select it.
    let mut directories = metadata
        .workspace_packages()
        .into_iter()
        .filter_map(|package| package.manifest_path.parent())
        .collect::<Vec<_>>();
    directories.push(root.as_path());
    // #[gamma::skip(iter.remove_sort, tag = "non-contract", reason = "Directory order affects only duplicate reads and which invalid configuration is reported first. Cleanup combines all valid lists without directory precedence.")]
    directories.sort_unstable();
    // #[gamma::skip(iter.remove_dedup, tag = "performance-only", reason = "Reading the same configuration again adds only a duplicate errors list, removed by the policy deduplication below.")]
    directories.dedup();
    let mut policies = vec![config.errors];
    for dir in directories.into_iter().filter(|dir| *dir != selected) {
        let errors = Config::load(dir)?.errors;
        // #[gamma::skip(cond.always_true, tag = "performance-only", reason = "An empty policy emits no configured Err payloads. Even if sorted first, every nonempty list still gets its own scan and contributes the same identities.")]
        if !errors.is_empty() {
            policies.push(errors);
        }
    }
    // #[gamma::skip(iter.remove_sort, tag = "performance-only", reason = "Only order within a payload list contributes to identity. The all scan and the additional Err scans union their results in sets, so unsorted lists can only repeat work.")]
    policies.sort_unstable();
    // #[gamma::skip(iter.remove_dedup, tag = "performance-only", reason = "Scanning a duplicate payload list produces the same identities, which cleanup unions in sets.")]
    policies.dedup();
    let (mut cleaned, uncertain) = existing.cleaned(&root, &policies)?;
    if cleaned != existing {
        cleaned = Hints::merged(&existing, cleaned, true, &root)?;
    }
    let code = finish_promotion(
        host,
        args,
        PreparedPromotion {
            path: &path,
            base: None,
            existing: &existing,
            generation: Some(&generation),
            merged: &cleaned,
            omitted: 0,
        },
        styler,
    )?;
    if uncertain > 0 {
        writeln!(
            host.error(),
            "Cleanup kept all hints for {} because it could not determine which hints were stale.",
            quantity(uncertain, "file")
        )?;
    }
    Ok(code)
}

/// Implements `hints`.
///
/// Promoting rather than copying is the whole point of the command existing. A documented `cp` from
/// the scratch record would put a file in version control with a format nobody owns, no version, no
/// provenance, entries for mutants that were edited away three months ago, and — worst — every
/// verdict the record holds, which the next run would then be reading from somebody else's machine.
/// Everything this does that a copy does not is one of those problems:
///
/// - it admits only the tiers that cannot move a score, and drops the rest on the floor;
/// - it uses the workspace-relative identities persisted by the selected campaign instead of
///   rediscovering and reparsing the current population;
/// - it stamps the format version and the tool that wrote it;
/// - it writes atomically and reads back what it wrote.
///
/// Errors are surfaced rather than absorbed, which is the reverse of how the artifact is read. A
/// run consults the file automatically and must never fail over it, so reading is best-effort.
/// Writing it is something somebody asked for: incremental promotion therefore refuses an existing
/// generation it cannot understand, while `--replace` is the explicit permission to discard one.
/// Publication compares against the exact bytes used for the merge so concurrent writers cannot
/// silently replace one another.
#[cfg_attr(coverage_nightly, coverage(off))]
pub(super) fn hints<H: Host>(host: &mut H, args: &HintsArgs, styler: Styler) -> crate::Result<i32> {
    let selected = crate::paths::physical(&args.dir)?;
    if args.cleanup {
        return cleanup(host, args, &selected, styler);
    }
    let config = Config::load(&selected)?;
    let output = args.output.as_deref().or(config.hints_output.as_deref());
    promote_at(host, args, &selected, styler, |root| {
        destination(root, output, args.output.is_some())
    })
}

pub(super) fn promote<H: Host>(host: &mut H, args: &HintsArgs, explicit_output: bool, styler: Styler) -> crate::Result<i32> {
    let selected = crate::paths::physical(&args.dir)?;
    promote_at(host, args, &selected, styler, |root| {
        destination(root, args.output.as_deref(), explicit_output)
    })
}

fn promote_at<H: Host>(
    host: &mut H,
    args: &HintsArgs,
    selected: &Utf8Path,
    styler: Styler,
    resolve: impl Fn(&Utf8Path) -> crate::Result<Utf8PathBuf>,
) -> crate::Result<i32> {
    let (root, base, _lock, path) = crate::exec::claim_campaign_state_for(selected, args.cache_dir.as_deref(), resolve)?;
    let (existing, generation) = Hints::load_for_promotion_at(&path, args.replace)?;
    let record = promotion_record(
        args.replace,
        || crate::exec::partial_testing_record(&base),
        |strict| {
            if strict {
                RunRecord::load_required(&base)
            } else {
                Ok(RunRecord::load(&base))
            }
        },
    )?;
    let (promoted, omitted) = Hints::promoted_record(&record);
    let merged = if args.replace {
        Hints::merged(&existing, promoted, true, &root)?
    } else {
        Hints::merged_record(&existing, promoted, &record, &root)?
    };
    finish_promotion(
        host,
        args,
        PreparedPromotion {
            path: &path,
            base: Some(&base),
            existing: &existing,
            generation: generation.as_deref(),
            merged: &merged,
            omitted,
        },
        styler,
    )
}

/// Borrowed preparation snapshot for final preview/publication under the caller-held claim.
/// `generation` identifies the loaded `existing` artifact from which `merged` was derived.
#[derive(Clone, Copy)]
struct PreparedPromotion<'a> {
    path: &'a Utf8Path,
    base: Option<&'a Utf8Path>,
    existing: &'a Hints,
    generation: Option<&'a str>,
    merged: &'a Hints,
    omitted: usize,
}

fn finish_promotion<H: Host>(host: &mut H, args: &HintsArgs, promotion: PreparedPromotion<'_>, styler: Styler) -> crate::Result<i32> {
    finish_promotion_with(host, args, promotion, styler, Hints::write_from_locked)
}

fn finish_promotion_with<H: Host>(
    host: &mut H,
    args: &HintsArgs,
    promotion: PreparedPromotion<'_>,
    styler: Styler,
    publish: impl FnOnce(&Hints, &Utf8Path, Option<&str>) -> crate::Result<Promotion>,
) -> crate::Result<i32> {
    let PreparedPromotion {
        path,
        base,
        existing,
        generation,
        merged,
        omitted,
    } = promotion;
    let changes = merged.changes_from(existing);

    if omitted > 0 {
        writeln!(
            host.error(),
            "{} {} was outside the current campaign population or had no persisted source path and could not be promoted; generalized knowledge was preserved",
            styler.warning(),
            quantity(omitted, "exact hint")
        )?;
    }

    if let Some(base) = base
        && merged.is_empty()
        && existing.is_empty()
        && generation.is_none()
        && !args.replace
    {
        writeln!(
            host.error(),
            "{} nothing to promote: no run under `{base}` has recorded a killing test, build-order hint, or generalized test-order hint for the current population",
            styler.verb("Finished")
        )?;

        return Ok(EXIT_OK);
    }

    let compaction_only = changes.is_empty() && args.cleanup && merged != existing;
    let verb = if args.dry_run {
        "Preview"
    } else if !args.replace && generation.is_some() && changes.is_empty() && !compaction_only {
        "Unchanged"
    } else if publish(merged, path, generation)?.changed {
        "Wrote"
    } else {
        "Unchanged"
    };

    writeln!(
        host.error(),
        "{} `{}`: {}, {}, {}, and {}",
        styler.verb(verb),
        encode_controls(path.as_str()),
        format_args!("{} added", quantity(changes.added, "record")),
        format_args!("{} updated", quantity(changes.updated, "record")),
        format_args!("{} removed", quantity(changes.removed, "record")),
        format_args!("{} preserved", quantity(changes.preserved, "record"))
    )?;
    if args.dry_run && compaction_only {
        writeln!(host.error(), "Cleanup would compact unused test sets.")?;
    }

    Ok(EXIT_OK)
}

fn promotion_record(
    replace: bool,
    partial: impl FnOnce() -> crate::Result<Option<RunRecord>>,
    completed: impl FnOnce(bool) -> crate::Result<RunRecord>,
) -> crate::Result<RunRecord> {
    if replace {
        return completed(true);
    }
    match partial()? {
        Some(record) => Ok(record),
        None => completed(false),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::fs;

    use serde_json::{from_value, json, to_value};

    use super::*;
    use crate::error::error;
    use crate::testing::{Sink, workdir};

    const EMPTY_HINTS: &str = concat!(
        "version: 4\ntool: cargo-gamma fixture\ncontext:\n",
        "  repo_sha: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'\n  generated_on: '2026-09-16'\nfiles: []\n"
    );

    fn with_workspace_metadata<T>(root: &Utf8Path, operation: impl FnOnce() -> T) -> T {
        let metadata = json!({
            "packages": [], "workspace_members": [], "workspace_root": root,
            "target_directory": root.join("target"), "version": 1
        });
        crate::discover::with_metadata_reader(Box::new(move |_| Ok(from_value(metadata.clone()).unwrap())), operation)
    }

    fn recovered_nonempty_hints() -> Hints {
        let mutant = crate::model::Mutant {
            file: camino::Utf8PathBuf::from("lib.rs").into(),
            outcome: crate::model::Outcome::CompileError,
            ..crate::fixtures::mutant()
        };
        let population = [mutant];
        let mut wire = to_value(RunRecord::default()).unwrap();
        wire["files"] = json!([{
            "path": "lib.rs", "digest": "controlled", "size": 0,
            "mutants": [{"id": population[0].id, "outcome": population[0].outcome}]
        }]);
        let record = from_value(wire).unwrap();
        let hints = Hints::promoted(&record, &population);
        assert!(!hints.is_empty());
        hints
    }

    #[test]
    fn recovered_empty_promotion_previews_removal_of_existing_knowledge_instead_of_claiming_nothing_to_promote() {
        let root = camino::Utf8Path::new("never-read-promotion-root");
        let existing = recovered_nonempty_hints();
        let merged = Hints::default();
        let mut host = crate::testing::Sink::default();
        let exit = finish_promotion(
            &mut host,
            &HintsArgs {
                dir: root.to_owned(),
                cache_dir: None,
                replace: false,
                dry_run: true,
                ..HintsArgs::default()
            },
            PreparedPromotion {
                path: &hints_path(root),
                base: Some(root),
                existing: &existing,
                generation: None,
                merged: &merged,
                omitted: 0,
            },
            Styler::new(false),
        )
        .unwrap();
        assert_eq!(exit, EXIT_OK);
        assert_eq!(host.out().len(), 0);
        assert_eq!(
            host.err(),
            format!(
                "     Preview `{}`: 0 records added, 0 records updated, 1 record removed, and 0 records preserved\n",
                hints_path(root)
            )
        );
    }

    #[test]
    fn fresh_output_validation_and_cleanup_preserve_metadata_errors() {
        crate::discover::with_metadata_reader(
            Box::new(|_| Err(cargo_metadata::Error::Io(std::io::Error::other("metadata unavailable")))),
            || {
                let error = validate_automatic_output(&RunArgs::default()).unwrap_err();
                assert!(error.to_string().contains("metadata unavailable"), "{error}");
                let error = cleanup(&mut Sink::default(), &HintsArgs::default(), Utf8Path::new("."), Styler::new(false)).unwrap_err();
                assert!(error.to_string().contains("metadata unavailable"), "{error}");
            },
        );
    }

    #[test]
    fn resumed_output_validation_requires_an_owned_campaign_even_with_live_metadata() {
        let dir = workdir("hints-resume-");
        let root = Utf8Path::from_path(dir.path()).unwrap();
        let mut args = RunArgs {
            resume_testing: true,
            ..RunArgs::default()
        };
        args.select.dir = root.to_owned();
        args.measure.cache_dir = Some(root.join("unowned"));
        let error = with_workspace_metadata(root, || validate_automatic_output(&args)).unwrap_err();
        assert!(error.message().contains("campaign owner"), "{error}");
    }

    #[test]
    fn cleanup_returns_path_errors_for_the_selection_and_workspace_root() {
        let dir = workdir("cleanup-path-");
        let root = Utf8Path::from_path(dir.path()).unwrap();
        let invalid = root.join("invalid\0path");
        for (selected, workspace) in [(invalid.as_path(), root), (root, invalid.as_path())] {
            let args = HintsArgs {
                dir: selected.to_owned(),
                cleanup: true,
                ..HintsArgs::default()
            };
            let error = with_workspace_metadata(workspace, || hints(&mut Sink::default(), &args, Styler::new(false))).unwrap_err();
            assert!(error.message().contains("could not resolve"), "{error}");
        }
    }

    #[test]
    fn cleanup_reports_uncertain_files_once_in_previews_and_publication() {
        let dir = workdir("cleanup-uncertain-");
        let root = Utf8Path::from_path(dir.path()).unwrap();
        let selected = root.join("member");
        fs::create_dir(&selected).unwrap();
        fs::write(selected.join("gamma.toml"), "hints-output = 'shared.yaml'").unwrap();
        let path = root.join("shared.yaml");
        let original = EMPTY_HINTS.replace(
            "files: []",
            "files:\n- path: lib.rs\n  killers: []\n  mutants:\n  - id: deadbeefcafe\n    unviable: true\n  - id: deadbeefabcd\n    unviable: true",
        );
        fs::write(&path, &original).unwrap();
        fs::write(root.join("lib.rs"), "fn f() { helper(); }").unwrap();
        with_workspace_metadata(root, || {
            let mut args = HintsArgs {
                cleanup: true,
                dir: selected,
                ..HintsArgs::default()
            };
            for dry_run in [true, false] {
                args.dry_run = dry_run;
                let mut host = Sink::default();
                hints(&mut host, &args, Styler::new(false)).unwrap();
                assert!(host.err().contains("2 records preserved"), "{}", host.err());
                assert!(host.err().contains("kept all hints for 1 file because"), "{}", host.err());
                assert_eq!(fs::read_to_string(&path).unwrap(), original);
            }
            crate::testing::fails_at_every_line(2, |host| hints(host, &args, Styler::new(false)).map(|_| ()));
            fs::write(root.join("lib.rs"), [0xff]).unwrap();
            let failure = hints(&mut Sink::default(), &args, Styler::new(false)).unwrap_err();
            assert!(failure.message().contains("lib.rs"), "{failure}");
            assert_eq!(fs::read_to_string(&path).unwrap(), original);
            fs::write(&path, EMPTY_HINTS).unwrap();
            let mut host = Sink::default();
            hints(&mut host, &args, Styler::new(false)).unwrap();
            assert!(!host.err().contains("kept all hints"), "{}", host.err());
        });
    }

    #[test]
    fn promotion_propagates_invalid_directory_and_configuration_errors() {
        let dir = workdir("hints-invalid-config-");
        let root = Utf8Path::from_path(dir.path()).unwrap();
        let mut args = HintsArgs {
            dir: root.join("invalid\0path"),
            ..HintsArgs::default()
        };
        let failure = hints(&mut Sink::default(), &args, Styler::new(false)).unwrap_err();
        assert!(failure.message().contains("could not resolve"), "{failure}");
        let failure = promote(&mut Sink::default(), &args, false, Styler::new(false)).unwrap_err();
        assert!(failure.message().contains("could not resolve"), "{failure}");
        args.dir = root.to_owned();
        fs::write(root.join("gamma.toml"), "hints-output = '../outside.yaml'").unwrap();
        let failure = hints(&mut Sink::default(), &args, Styler::new(false)).unwrap_err();
        assert!(failure.is_usage() && failure.message().contains("hints-output"), "{failure}");
    }

    #[test]
    fn cleanup_requires_the_workspace_lock_even_without_a_campaign() {
        let dir = workdir("cleanup-lock-");
        let root = crate::paths::physical(Utf8Path::from_path(dir.path()).unwrap()).unwrap();
        let _lock = crate::exec::claim_workspace(&root).unwrap();
        let error = with_workspace_metadata(&root, || {
            cleanup(&mut Sink::default(), &HintsArgs::default(), &root, Styler::new(false))
        })
        .unwrap_err();
        assert!(error.is_usage() && error.message().contains("already using"), "{error}");
    }

    #[test]
    fn cleanup_checks_root_and_selected_configuration_for_an_explicit_shared_output() {
        let dir = workdir("cleanup-config-");
        let base = Utf8Path::from_path(dir.path()).unwrap();
        let root = base.join("workspace");
        let selected = root.join("nested");
        fs::create_dir_all(&selected).unwrap();
        let output = base.join("shared.yaml");
        fs::write(&output, EMPTY_HINTS).unwrap();
        let args = HintsArgs {
            cleanup: true,
            dir: selected.clone(),
            output: Some(output.clone()),
            ..HintsArgs::default()
        };
        with_workspace_metadata(&root, || {
            for directory in [&root, &selected] {
                let config = directory.join("gamma.toml");
                fs::write(&config, "errors = [").unwrap();
                let error = hints(&mut Sink::default(), &args, Styler::new(false)).unwrap_err();
                assert!(error.is_usage() && error.message().contains("gamma.toml"), "{error}");
                assert_eq!(fs::read_to_string(&output).unwrap(), EMPTY_HINTS);
                fs::remove_file(config).unwrap();
            }
        });
    }

    #[test]
    fn missing_cleanup_input_propagates_a_diagnostic_write_failure() {
        let dir = crate::testing::workdir("missing-cleanup-input-");
        let root = Utf8Path::from_path(dir.path()).unwrap();
        let failure = with_workspace_metadata(root, || {
            cleanup(&mut crate::testing::BrokenHost, &HintsArgs::default(), root, Styler::new(false))
        })
        .unwrap_err();
        assert!(failure.to_string().contains("broken pipe"), "{failure}");
        assert!(!hints_path(root).exists());
    }

    #[test]
    fn recovered_nothing_to_promote_returns_its_diagnostic_writer_error_without_touching_a_hint_file() {
        let root = camino::Utf8Path::new("never-read-promotion-root");
        let empty = Hints::default();
        let result = finish_promotion(
            &mut crate::testing::BrokenHost,
            &HintsArgs {
                dir: root.to_owned(),
                cache_dir: None,
                replace: false,
                dry_run: false,
                ..HintsArgs::default()
            },
            PreparedPromotion {
                path: &hints_path(root),
                base: Some(root),
                existing: &empty,
                generation: None,
                merged: &empty,
                omitted: 0,
            },
            Styler::new(false),
        );
        assert_eq!(result.unwrap_err().to_string(), "I/O error: broken pipe");
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native publication failure requires filesystem access; pure promotion tests remain enabled"
    )]
    fn recovered_unchanged_promotion_without_a_loaded_generation_still_attempts_publication_and_returns_its_native_error() {
        let root = camino::Utf8Path::new("invalid\0promotion-root");
        let existing = recovered_nonempty_hints();
        let merged = existing.clone();
        let mut host = crate::testing::Sink::default();
        let result = finish_promotion(
            &mut host,
            &HintsArgs {
                dir: root.to_owned(),
                cache_dir: None,
                replace: false,
                dry_run: false,
                ..HintsArgs::default()
            },
            PreparedPromotion {
                path: &hints_path(root),
                base: Some(root),
                existing: &existing,
                generation: None,
                merged: &merged,
                omitted: 0,
            },
            Styler::new(false),
        );
        assert_eq!(result.unwrap_err().message(), format!("could not write `{}`", hints_path(root)));
        assert_eq!(host.out().len(), 0);
        assert_eq!(host.err().len(), 0);
    }

    #[test]
    fn cleanup_previews_only_compaction_without_logical_changes() {
        let original = EMPTY_HINTS.to_owned()
            + "generalized:\n  version: 3\n  items: []\n  binaries: []\n  reach: []\n"
            + "  testSets:\n  - - package: subject\n      target: lib\n      test: unused\n";
        let existing = Hints::parse(&original).unwrap();
        let path = Utf8Path::new("shared.yaml");
        let (merged, _) = existing.cleaned(Utf8Path::new("workspace"), &[]).unwrap();
        let promotion = PreparedPromotion {
            path,
            base: None,
            existing: &existing,
            generation: Some(&original),
            merged: &merged,
            omitted: 0,
        };
        let mut args = HintsArgs {
            cleanup: true,
            dry_run: true,
            ..HintsArgs::default()
        };
        let styler = Styler::new(false);
        let refuse_publication =
            |_: &Hints, _: &Utf8Path, _: Option<&str>| -> crate::Result<Promotion> { panic!("previews cannot publish") };
        let mut preview = Sink::default();
        finish_promotion_with(&mut preview, &args, promotion, styler, refuse_publication).unwrap();
        assert!(preview.err().contains("compact unused test sets"), "{}", preview.err());
        crate::testing::fails_at_every_line(2, |host| {
            finish_promotion_with(host, &args, promotion, styler, refuse_publication).map(|_| ())
        });

        let mut removed = Sink::default();
        let with_records = recovered_nonempty_hints();
        finish_promotion_with(
            &mut removed,
            &args,
            PreparedPromotion {
                existing: &with_records,
                ..promotion
            },
            styler,
            refuse_publication,
        )
        .unwrap();
        assert!(removed.err().contains("1 record removed"), "{}", removed.err());
        assert!(!removed.err().contains("compact unused test sets"), "{}", removed.err());

        args.dry_run = false;
        let mut published = Sink::default();
        finish_promotion_with(&mut published, &args, promotion, styler, |_, _, _| {
            Ok(Promotion {
                changed: true,
                ..Promotion::default()
            })
        })
        .unwrap();
        assert!(published.err().contains("Wrote"), "{}", published.err());
        assert!(!published.err().contains("would compact"), "{}", published.err());
    }

    #[test]
    fn replacement_reports_unchanged_when_publication_keeps_the_same_bytes() {
        let existing = Hints::parse(EMPTY_HINTS).unwrap();
        let mut host = Sink::default();
        finish_promotion_with(
            &mut host,
            &HintsArgs {
                replace: true,
                ..HintsArgs::default()
            },
            PreparedPromotion {
                path: Utf8Path::new("shared.yaml"),
                base: Some(Utf8Path::new("campaign")),
                existing: &existing,
                generation: Some(EMPTY_HINTS),
                merged: &existing,
                omitted: 0,
            },
            Styler::new(false),
            |_, _, _| Ok(Promotion::default()),
        )
        .unwrap();
        assert!(host.err().contains("Unchanged"), "{}", host.err());
    }

    #[test]
    fn ordinary_unchanged_promotion_preserves_the_loaded_generation_despite_refreshed_context() {
        let root = Utf8Path::new("unused");
        let original = format!(
            "# retained formatting\nversion: 4\ntool: cargo-gamma fixture\ncontext:\n  repo_sha: '{}'\n  generated_on: '2026-09-16'\nfiles:\n- path: src/lib.rs\n  killers: []\n  mutants:\n  - id: deadbeefcafe\n    unviable: true\n",
            "a".repeat(40)
        );
        let existing = Hints::parse(&original).unwrap();
        let merged = Hints::parse(&original.replace(&"a".repeat(40), &"b".repeat(40))).unwrap();
        assert!(merged.changes_from(&existing).is_empty());
        assert_ne!(merged, existing);
        let mut host = crate::testing::Sink::default();
        assert_eq!(
            finish_promotion_with(
                &mut host,
                &HintsArgs::default(),
                PreparedPromotion {
                    path: &hints_path(root),
                    base: Some(root),
                    existing: &existing,
                    generation: Some(&original),
                    merged: &merged,
                    omitted: 0,
                },
                Styler::new(false),
                |_, _, _| panic!("refreshing provenance alone must not publish"),
            )
            .unwrap(),
            EXIT_OK
        );
        assert!(host.err().contains("Unchanged"), "{}", host.err());
    }

    #[cfg(all(feature = "system-tests", not(miri)))]
    mod native_acceptance {
        use super::*;
        use crate::testing::fails_at_every_line;

        fn promotion_args(root: &camino::Utf8Path, replace: bool, dry_run: bool) -> HintsArgs {
            HintsArgs {
                dir: root.to_owned(),
                cache_dir: None,
                replace,
                dry_run,
                ..HintsArgs::default()
            }
        }

        fn promotion_fixture(root: &camino::Utf8Path, revision: char, id: Option<&str>) -> (Hints, String) {
            let files = id.map_or_else(
                || "[]".to_owned(),
                |id| format!("\n- path: src/lib.rs\n  killers: []\n  mutants:\n  - id: {id}\n    unviable: true"),
            );
            let text = format!(
                "version: 4\ntool: cargo-gamma fixture\ncontext:\n  repo_sha: '{}'\n  generated_on: '2026-09-16'\nfiles: {files}\n",
                revision.to_string().repeat(40)
            );
            std::fs::write(hints_path(root), &text).unwrap();
            let (hints, generation) = Hints::load_for_promotion(root, false).unwrap();
            assert_eq!(hints.is_empty(), id.is_none());
            assert_eq!(generation.as_deref(), Some(text.as_str()));
            (hints, text)
        }

        fn survivor_campaign(outcome: Option<crate::model::Outcome>) -> (tempfile::TempDir, HintsArgs, Option<String>) {
            let directory = crate::testing::workdir("hints-actual-campaign-");
            crate::testing::write_project(
                directory.path(),
                &[
                    (
                        "Cargo.toml",
                        "[package]\nname = \"subject\"\nversion = \"0.0.0\"\nedition = \"2024\"\n[workspace]\n",
                    ),
                    ("src/lib.rs", "pub fn value() -> i32 { 42 }\n"),
                ],
            );
            let root = camino::Utf8Path::from_path(directory.path()).expect("fixture roots are UTF-8");
            let root = crate::paths::physical(root).expect("fixture roots can be normalized");
            let base = root.join("target/campaign");
            std::fs::create_dir_all(&base).expect("campaign fixture directory can be created");
            crate::exec::mark_cache_owned_for_test(&root, &base);
            let parsed =
                crate::parse::SourceFile::parse("src/lib.rs", "pub fn value() -> i32 { 42 }\n".to_owned()).expect("fixture Rust is valid");
            let selection = crate::ops::Selection::parse("literal.int_to_zero").expect("fixture mutator exists");
            let candidates = crate::ops::collect_candidates(&parsed, &selection);
            let mut mutants = crate::ops::into_mutants(&parsed, "subject", candidates);
            if let Some(outcome) = outcome {
                for mutant in &mut mutants {
                    mutant.outcome = outcome;
                }
            } else {
                mutants.clear();
            }
            let id = mutants.first().map(|mutant| mutant.id.to_string());
            let context = crate::discover::record_context(&crate::discover::RecordContext {
                toolchain: Some("fixture"),
                ..crate::discover::RecordContext::default()
            })
            .expect("the fixture has a named compiler identity");
            RunRecord::from_run(&root, &mutants, &context, &[root.join("src")]).store(&base, &root);
            RunRecord::load_required(&base).expect("the real record constructor published a readable campaign");
            let args = HintsArgs {
                dir: root,
                cache_dir: Some(base),
                replace: false,
                dry_run: false,
                ..HintsArgs::default()
            };
            (directory, args, id)
        }

        #[test]
        #[cfg(any(unix, windows))]
        fn promotion_requires_explicit_permission_for_a_redirected_output() {
            let (_directory, mut args, _) = survivor_campaign(None);
            let outside = workdir("shared-hints-");
            let target = Utf8Path::from_path(outside.path()).unwrap();
            let link = args.dir.join("linked");
            #[cfg(unix)]
            std::os::unix::fs::symlink(target, &link).unwrap();
            #[cfg(windows)]
            crate::exec::junction_for_test(&link, target);
            fs::write(args.dir.join("gamma.toml"), "hints-output = 'linked/shared.yaml'").unwrap();
            let styler = Styler::new(false);
            let failure = hints(&mut Sink::default(), &args, styler).unwrap_err();
            assert!(
                failure.is_usage() && failure.message().contains("outside its permitted root"),
                "{failure}"
            );
            args.output = Some("linked/shared.yaml".into());
            let failure = promote(&mut Sink::default(), &args, false, styler).unwrap_err();
            assert!(
                failure.is_usage() && failure.message().contains("outside its permitted root"),
                "{failure}"
            );
            let mut host = Sink::default();
            promote(&mut host, &args, true, styler).unwrap();
            assert!(host.err().contains("nothing to promote"), "{}", host.err());
        }

        #[test]
        fn survivor_actual_hint_command_keeps_color_and_returns_native_path_lock_and_partial_ledger_errors() {
            let (_directory, mut args, _) = survivor_campaign(None);
            let mut host = Sink::default();
            assert_eq!(
                hints(&mut host, &args, Styler::new(true)).expect("an empty retained campaign is valid"),
                EXIT_OK
            );
            assert!(host.err().contains("\x1b["), "{}", host.err());
            assert!(host.err().contains("nothing to promote"), "{}", host.err());
            let root = args.dir.clone();
            args.dir = root.join("\0");
            let error = hints(&mut Sink::default(), &args, Styler::new(false))
                .expect_err("an embedded NUL is a native physical-path error before any campaign lookup");
            assert!(error.to_string().contains("could not resolve"), "{error}");
            args.dir = root.clone();
            {
                let _lock = crate::exec::claim_workspace(&root).expect("the fixture holds the actual workspace lock");
                hints(&mut Sink::default(), &args, Styler::new(false)).expect_err("an active workspace cannot be claimed for promotion");
            }
            let ledger = args
                .cache_dir
                .as_ref()
                .expect("fixture uses an explicit campaign cache")
                .join("testing-phase.json");
            std::fs::write(&ledger, "[").expect("an interrupted campaign ledger can be malformed");
            let error =
                hints(&mut Sink::default(), &args, Styler::new(false)).expect_err("an existing corrupt partial ledger must not be ignored");
            assert!(error.to_string().contains("testing"), "{error}");
        }

        #[test]
        fn survivor_actual_hint_command_distinguishes_incremental_and_replacement_knowledge() {
            let (_directory, mut args, id) = survivor_campaign(Some(crate::model::Outcome::CompileError));
            let head = crate::fixtures::commit_git_fixture(&args.dir, "src/lib.rs");
            let id = id.expect("the actual parsed source produced an unviable mutant");
            for replace in [false, true] {
                let _existing = promotion_fixture(&args.dir, 'a', Some("deadbeefcafe"));
                args.replace = replace;
                hints(&mut Sink::default(), &args, Styler::new(false)).expect("actual offline promotion can capture the fixture commit");
                let published = std::fs::read_to_string(hints_path(&args.dir)).expect("promotion published its checked artifact");
                assert!(published.contains(&head), "{published}");
                assert!(published.contains(&id), "{published}");
                assert_eq!(published.contains("deadbeefcafe"), !replace, "{published}");
            }
        }

        #[test]
        fn survivor_actual_hint_command_returns_native_provenance_failures_from_both_merge_policies() {
            let (_directory, mut args, _) = survivor_campaign(Some(crate::model::Outcome::CompileError));
            std::fs::write(args.dir.join(".git"), "not a gitdir directive\n").expect("a real invalid repository boundary can be created");
            for replace in [false, true] {
                args.replace = replace;
                let mut host = Sink::default();
                let error = hints(&mut host, &args, Styler::new(false))
                    .expect_err("changed knowledge cannot invent commit provenance when native git refuses the repository");
                assert!(
                    error.to_string().contains("HEAD") && error.to_string().contains("hints provenance"),
                    "{error}"
                );
                assert!(host.err().is_empty(), "a failed merge must not claim successful promotion");
                assert!(!hints_path(&args.dir).exists(), "failed provenance must not publish an artifact");
            }
        }

        #[test]
        fn survivor_hint_promotion_preview_and_empty_replacement_have_distinct_exact_outputs_and_effects() {
            let directory = crate::testing::workdir("hints-preview-boundaries-");
            let root = camino::Utf8Path::from_path(directory.path()).unwrap();
            let path = hints_path(root);
            let (empty, _) = promotion_fixture(root, 'a', None);
            std::fs::remove_file(&path).unwrap();
            let absent = Hints::default();
            for (replace, dry_run, expected) in [
                (
                    false,
                    false,
                    format!(
                        "Finished nothing to promote: no run under `{root}` has recorded a killing test, build-order hint, or generalized test-order hint for the current population\n"
                    ),
                ),
                (
                    true,
                    true,
                    format!("Preview `{path}`: 0 records added, 0 records updated, 0 records removed, and 0 records preserved\n"),
                ),
                (
                    true,
                    false,
                    format!("Wrote `{path}`: 0 records added, 0 records updated, 0 records removed, and 0 records preserved\n"),
                ),
            ] {
                let mut host = Sink::default();
                assert_eq!(
                    finish_promotion(
                        &mut host,
                        &promotion_args(root, replace, dry_run),
                        PreparedPromotion {
                            path: &hints_path(root),
                            base: Some(root),
                            existing: &absent,
                            generation: None,
                            merged: &empty,
                            omitted: 0,
                        },
                        Styler::new(false),
                    )
                    .unwrap(),
                    EXIT_OK
                );
                assert_eq!(host.err().trim_start(), expected);
                assert_eq!(host.out().len(), 0);
                assert_eq!(path.exists(), replace && !dry_run);
            }
            let (merged, _) = promotion_fixture(root, 'b', Some("deadbeefcafe"));
            std::fs::remove_file(&path).unwrap();
            let mut host = Sink::default();
            finish_promotion(
                &mut host,
                &promotion_args(root, false, true),
                PreparedPromotion {
                    path: &hints_path(root),
                    base: Some(root),
                    existing: &absent,
                    generation: None,
                    merged: &merged,
                    omitted: 1,
                },
                Styler::new(false),
            )
            .unwrap();
            assert_eq!(
                host.err(),
                format!(
                    "     warning 1 exact hint was outside the current campaign population or had no persisted source path and could not be promoted; generalized knowledge was preserved\n     Preview `{path}`: 1 record added, 0 records updated, 0 records removed, and 0 records preserved\n"
                )
            );
            assert!(!path.exists(), "preview must not publish its promoted knowledge");
        }

        #[test]
        fn survivor_hint_publication_distinguishes_new_changed_unchanged_and_replaced_provenance() {
            let directory = crate::testing::workdir("hints-publication-generations-");
            let root = camino::Utf8Path::from_path(directory.path()).unwrap();
            let path = hints_path(root);
            let (existing, old) = promotion_fixture(root, 'a', Some("deadbeefcafe"));
            let (refreshed, new) = promotion_fixture(root, 'b', Some("deadbeefcafe"));
            let (changed, _) = promotion_fixture(root, 'c', Some("abcdefabcdef"));
            let empty = Hints::default();
            for (replace, generation, previous, merged, expected_verb, added, removed, preserved) in [
                (false, None, &empty, &existing, "Wrote", 1, 0, 0),
                (false, Some(old.as_str()), &existing, &existing, "Unchanged", 0, 0, 1),
                (false, Some(old.as_str()), &existing, &changed, "Wrote", 1, 1, 0),
                (true, Some(old.as_str()), &existing, &refreshed, "Wrote", 0, 0, 1),
            ] {
                if let Some(generation) = generation {
                    std::fs::write(&path, generation).unwrap();
                } else {
                    std::fs::remove_file(&path).unwrap();
                }
                let mut host = Sink::default();
                finish_promotion(
                    &mut host,
                    &promotion_args(root, replace, false),
                    PreparedPromotion {
                        path: &hints_path(root),
                        base: Some(root),
                        existing: previous,
                        generation,
                        merged,
                        omitted: 0,
                    },
                    Styler::new(false),
                )
                .unwrap();
                assert_eq!(
                    host.err().trim_start(),
                    format!(
                        "{expected_verb} `{path}`: {added} {} added, 0 records updated, {removed} {} removed, and {preserved} {} preserved\n",
                        if added == 1 { "record" } else { "records" },
                        if removed == 1 { "record" } else { "records" },
                        if preserved == 1 { "record" } else { "records" },
                    )
                );
                let published = std::fs::read_to_string(&path).unwrap();
                if replace {
                    assert!(published.contains("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
                    assert_ne!(published, old);
                    assert!(new.contains("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
                } else if added == 0 {
                    assert_eq!(published, old, "unchanged incremental promotion retains exact generation bytes");
                } else {
                    let observed = Hints::load(root).changes_from(merged);
                    assert!(observed.is_empty());
                    assert_eq!(observed.preserved, 1);
                }
            }
        }

        #[test]
        fn survivor_hint_promotion_returns_publication_and_each_diagnostic_writer_failure() {
            let directory = crate::testing::workdir("hints-writer-boundaries-");
            let root = camino::Utf8Path::from_path(directory.path()).unwrap();
            let path = hints_path(root);
            let (merged, _) = promotion_fixture(root, 'a', Some("deadbeefcafe"));
            let existing = Hints::default();
            std::fs::remove_file(&path).unwrap();
            for dry_run in [false, true] {
                fails_at_every_line(2, |host| {
                    if path.exists() {
                        std::fs::remove_file(&path).unwrap();
                    }
                    finish_promotion(
                        host,
                        &promotion_args(root, false, dry_run),
                        PreparedPromotion {
                            path: &hints_path(root),
                            base: Some(root),
                            existing: &existing,
                            generation: None,
                            merged: &merged,
                            omitted: 1,
                        },
                        Styler::new(false),
                    )
                    .map(|_| ())
                });
            }
            if path.exists() {
                std::fs::remove_file(&path).unwrap();
            }
            std::fs::create_dir(&path).unwrap();
            let failure = finish_promotion(
                &mut Sink::default(),
                &promotion_args(root, false, false),
                PreparedPromotion {
                    path: &hints_path(root),
                    base: Some(root),
                    existing: &existing,
                    generation: None,
                    merged: &merged,
                    omitted: 0,
                },
                Styler::new(false),
            )
            .expect_err("a directory collision must reject hint publication without panicking");
            assert!(failure.to_string().contains("hints"));
            assert!(path.is_dir());
        }
    }

    #[test]
    fn replacement_requires_completed_evidence_without_reading_partial_state() {
        let failure = promotion_record(
            true,
            || panic!("replacement must never consult the interrupted campaign"),
            |strict| {
                assert!(strict, "replacement must strictly load a completed record");
                Err(error!("missing completed ledger"))
            },
        )
        .unwrap_err();
        assert_eq!(failure.message(), "missing completed ledger");
        let record = promotion_record(
            true,
            || panic!("replacement must never consult the interrupted campaign"),
            |strict| {
                assert!(strict);
                Ok(RunRecord::default())
            },
        )
        .unwrap();
        assert_eq!(to_value(record).unwrap(), to_value(RunRecord::default()).unwrap());
    }

    #[test]
    fn ordinary_promotion_prefers_partial_evidence_and_keeps_completed_fallback_best_effort() {
        let partial = promotion_record(
            false,
            || Ok(Some(RunRecord::default())),
            |_| panic!("partial evidence must take precedence over older completed evidence"),
        )
        .unwrap();
        assert_eq!(to_value(partial).unwrap(), to_value(RunRecord::default()).unwrap());
        let completed = promotion_record(
            false,
            || Ok(None),
            |strict| {
                assert!(!strict, "ordinary promotion retains best-effort completed-record loading");
                Ok(RunRecord::default())
            },
        )
        .unwrap();
        assert_eq!(to_value(completed).unwrap(), to_value(RunRecord::default()).unwrap());
        let failure = promotion_record(
            false,
            || Err(error!("corrupt interrupted checkpoint")),
            |_| panic!("a corrupt interrupted checkpoint must not fall back to old evidence"),
        )
        .unwrap_err();
        assert_eq!(failure.message(), "corrupt interrupted checkpoint");
    }
}
