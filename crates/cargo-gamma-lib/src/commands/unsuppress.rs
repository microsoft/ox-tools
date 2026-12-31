// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;

use camino::{Utf8Path, Utf8PathBuf};

use super::cli::UnsuppressArgs;
use super::dispatch::EXIT_OK;
use super::host::Host;
use super::suppress::{Written, recoverable, reject_external_sources, reverted};
use crate::discover::{Partition, Plan, ShardSlots};
use crate::error::error;
use crate::exec::CargoOptions;
use crate::report::{Styler, quantity};

/// Implements `unsuppress`.
///
/// Discovery on its own decides everything here, so nothing is built and no test is run: a directive
/// is idle when the mutants it would govern are not there, which is a fact about the source. That
/// makes this the cheap counterpart to `suppress`, which cannot know what it wants to write until a
/// run has watched every mutant misbehave.
///
/// The safety argument is the mirror of that module's. Writing a directive is dangerous because it
/// might suppress more than intended; removing one is dangerous because it might have been holding
/// something down that the report failed to notice. Both are answered the same way — do it, discover
/// again, compare the suppressed sets, and put the tree back if anything moved.
#[cfg(test)]
pub(super) fn unsuppress<H: Host>(host: &mut H, args: &UnsuppressArgs, styler: Styler) -> crate::Result<i32> {
    let config = crate::config::Config::resolve(&args.select)?;
    let cargo = config.cargo_options();

    unsuppress_with_cargo(host, args, styler, &cargo)
}

/// Implements `unsuppress` with the configuration generation dispatch already resolved.
#[cfg_attr(coverage_nightly, coverage(off))]
pub(super) fn unsuppress_with_cargo<H: Host>(
    host: &mut H,
    args: &UnsuppressArgs,
    styler: Styler,
    cargo: &CargoOptions,
) -> crate::Result<i32> {
    if !args.select.name_patterns.is_empty() {
        return Err(
            error!("`--re` cannot narrow `unsuppress`: it checks whether directives suppress any mutant in their source file").usage(),
        );
    }

    unsuppress_with_discovery(host, args, styler, cargo, |selection, shard| {
        crate::discover::plan_for_build(&args.select, selection, shard, cargo, &mut |_| {})
    })
}

fn unsuppress_with_discovery<H: Host>(
    host: &mut H,
    args: &UnsuppressArgs,
    styler: Styler,
    cargo: &CargoOptions,
    discover: impl FnOnce(&crate::ops::Selection, Option<ShardSlots>) -> crate::Result<Plan>,
) -> crate::Result<i32> {
    let selection = args.select.selection()?;
    let before = discover(&selection, args.select.partition()?.as_ref().map(Partition::slots))?;

    if before.idle.is_empty() {
        writeln!(
            host.error(),
            "{} nothing to remove: every skip directive in scope suppressed something",
            styler.verb("Finished")
        )?;

        return Ok(EXIT_OK);
    }

    let (removable, declined) = sort_out(&before)?;

    report_declined(host, &declined, styler)?;

    if removable.is_empty() {
        return Ok(EXIT_OK);
    }

    let written = remove_all(host, args, &before, &removable)?;

    let removed: usize = removable.values().map(|removal| removal.lines.len()).sum();

    if !args.apply {
        writeln!(
            host.error(),
            "{} {} in {} would be removed; pass `--apply` to do it",
            styler.verb("Preview"),
            quantity(removed, "skip directive"),
            quantity(removable.len(), "file")
        )?;

        return Ok(EXIT_OK);
    }

    verify_or_revert_with_cargo(host, args, &before, removed, written, styler, cargo)
}

/// Rewrites every file with an idle directive in it, putting back whatever it wrote if any of them
/// fails.
///
/// The mirror of `suppress`'s compensation, for the same reason. A read, a parse or a write can
/// fail on file N with files 1 to N-1 already rewritten, and stopping there would leave directives
/// deleted out of somebody's source by a command that reported failure — the outcome `--apply` is a
/// deliberate opt-in for, arrived at by accident.
fn remove_all<H: Host>(host: &mut H, args: &UnsuppressArgs, before: &Plan, removable: &Removals) -> crate::Result<Written> {
    if args.apply {
        let paths: Vec<&Utf8Path> = removable.keys().map(Utf8PathBuf::as_path).collect();

        reject_external_sources(&before.root, &paths)?;
        recoverable(&before.root, &paths, args.allow_dirty)?;
    }

    let mut written = Written::new();

    match remove_directives(host, args, before, removable, &mut written) {
        Ok(()) => Ok(written),

        Err(cause) => Err(reverted(&before.root, written, cause)),
    }
}

/// Rewrites each file without its idle directives, recording what it held before in `written`.
///
/// Every step is fallible and every step uses `?`, so this stops where it fails: what it has
/// already changed is in `written`, and putting that back is the caller's business. Leaving those
/// files rewritten after the command has failed would be a directive silently deleted from
/// somebody's source — the same hazard `--apply` is a deliberate opt-in for.
#[cfg_attr(coverage_nightly, coverage(off))]
fn remove_directives<H: Host>(
    host: &mut H,
    args: &UnsuppressArgs,
    before: &Plan,
    removable: &Removals,
    written: &mut Written,
) -> crate::Result<()> {
    for (path, removal) in removable {
        let absolute = before.root.join(path);
        let source = crate::parse::strip_bom(&removal.text);
        let mut after = crate::fix::remove(source, &removal.lines);

        if removal.text.len() != source.len() {
            after.insert(0, crate::parse::BOM);
        }

        // Parsing before writing, not after: a file that does not parse must never reach the disk,
        // because the revert path is only as good as the copy it holds.
        let _ = syn::parse_file(&after)
            .map_err(|cause| error!("removing the directives would leave {absolute} unparseable").caused_by(cause))?;

        if args.apply {
            // The path discovery accepted is lexical, because it has to preserve how a source is
            // named in reports. Publishing is physical: a source symlink that leaves the
            // workspace must never turn an edit requested here into a write elsewhere.
            let destination = crate::paths::require_within(&absolute, &before.root, "a source edit")?;

            // Read again, not to work from, but to check that the text the line numbers were
            // validated against is still the text on disk. The generation check in `sort_out`
            // protects the planned directive; this one covers a save after that check but before
            // publication. A line delete must never take out whatever moved into its position.
            let current = fs::read_to_string(&destination).map_err(|cause| error!("could not read `{absolute}`").caused_by(cause))?;

            if current != removal.text {
                return Err(error!(
                    "`{absolute}` changed since the run that planned this edit; nothing was removed from it"
                ));
            }

            // `current` is the generation the directive lines were validated against. Checking it
            // again after staging catches changes through that comparison. A non-cooperating save
            // in the syscall interval after comparison is outside the publication API's guarantee.
            match crate::elements::write_if_unchanged(&before.root, &destination, Some(&current), &after)? {
                crate::elements::Publication::Conflict => {
                    return Err(error!(
                        "`{absolute}` changed while this command was preparing to publish its edit; the editor's bytes were left alone"
                    ));
                }
                crate::elements::Publication::Published => {
                    written.push(super::suppress::WrittenFile::new(destination, current, after));
                }
                crate::elements::Publication::PublishedUndurable(cause) => {
                    // The directive is already gone from the visible generation. Keep its
                    // rollback state before reporting that the parent directory was not synced.
                    written.push(super::suppress::WrittenFile::new(destination, current, after));
                    return Err(cause);
                }
            }
        } else {
            write!(host.results(), "{}", crate::fix::diff(path, &removal.text, &after))?;
        }
    }

    Ok(())
}

/// What is to be deleted from each file, gathered so that one file is read and rewritten once.
type Removals = BTreeMap<Utf8PathBuf, Removal>;

/// The lines to delete from one file, and the text they were decided against.
///
/// The text travels with the line numbers because a line number means nothing without it: the
/// validation that decided line 42 holds a directive and the delete that takes line 42 out are two
/// operations over a file anybody else may write between them, and re-reading it for the second one
/// is what lets them disagree.
#[derive(Debug)]
struct Removal {
    /// The one-based lines holding a directive that a plain line delete removes cleanly.
    lines: BTreeSet<usize>,

    /// The file's contents at the moment those lines were validated.
    text: String,
}

/// Splits the idle directives into the ones a line delete removes cleanly and the ones it does not.
///
/// Grouped by file rather than kept flat, because the removal reads and rewrites each file once and
/// the line numbers within it have to be applied together.
#[cfg_attr(coverage_nightly, coverage(off))]
fn sort_out(plan: &Plan) -> crate::Result<(Removals, Vec<&crate::suppress::Idle>)> {
    let mut removable = Removals::new();
    let mut declined = Vec::new();
    let mut sources: BTreeMap<&Utf8PathBuf, (String, Vec<String>)> = BTreeMap::new();

    for idle in &plan.idle {
        let (text, lines) = match sources.entry(&idle.file) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let path = plan.root.join(&idle.file);
                let text = fs::read_to_string(&path).map_err(|cause| error!("could not read `{path}`").caused_by(cause))?;
                let source = crate::parse::strip_bom(&text);
                let Some(recorded) = plan.digests.get(&idle.file) else {
                    return Err(error!(
                        "`{path}` has no recorded generation for this planned edit; the planned directive was left alone"
                    ));
                };

                // A removable-looking current line is not enough: an editor could have replaced
                // the idle directive with a live one at the same line. The digest binds the line
                // deletion to the exact source discovery classified as idle.
                if crate::discover::digest(source.as_bytes()) != *recorded {
                    return Err(error!(
                        "`{path}` changed since the run that planned this edit; the planned directive was left alone. Re-run to plan against the file as it is now"
                    ));
                }

                let split = source.lines().map(str::to_owned).collect();

                entry.insert((text, split))
            }
        };

        if idle
            .line
            .checked_sub(1)
            .and_then(|index| lines.get(index))
            .is_some_and(|line| crate::fix::removable(line))
        {
            // The text is carried out with the line numbers rather than read again by the removal,
            // so that what was validated and what is edited are one and the same bytes.
            let entry = removable.entry(idle.file.clone()).or_insert_with(|| Removal {
                lines: BTreeSet::new(),
                text: text.clone(),
            });

            let _ = entry.lines.insert(idle.line);
        } else {
            declined.push(idle);
        }
    }

    Ok((removable, declined))
}

/// Names the idle directives that were left alone, and says why.
///
/// Silence here would be the worst outcome: the run has just reported these as suppressing nothing,
/// and a removal that quietly skips them leaves the user believing they are gone.
#[cfg_attr(coverage_nightly, coverage(off))]
fn report_declined<H: Host>(host: &mut H, declined: &[&crate::suppress::Idle], styler: Styler) -> crate::Result<()> {
    if declined.is_empty() {
        return Ok(());
    }

    writeln!(
        host.error(),
        "{} {} share a line with something else and must be removed by hand",
        styler.verb("Skipping"),
        quantity(declined.len(), "skip directive")
    )?;

    for idle in declined {
        writeln!(host.error(), "  {}:{}: skip({})", idle.file, idle.line, idle.selectors)?;
    }

    Ok(())
}

/// Re-runs discovery over the edited tree and reverts unless nothing about the population moved.
///
/// The check is exact, and that is what makes this safe to run unattended. A directive that
/// suppressed nothing cannot, by removing it, change anything at all: the same mutants must be
/// found, and the same ones must still be suppressed. Anything else means the report that named the
/// directive was wrong, and the tree goes back.
#[cfg(test)]
fn verify_or_revert<H: Host>(
    host: &mut H,
    args: &UnsuppressArgs,
    before: &Plan,
    removed: usize,
    written: Written,
    styler: Styler,
) -> crate::Result<i32> {
    let config = crate::config::Config::resolve(&args.select)?;
    let cargo = config.cargo_options();

    verify_or_revert_with_cargo(host, args, before, removed, written, styler, &cargo)
}

/// Verifies against the Cargo options that planned the edit.
#[cfg_attr(coverage_nightly, coverage(off))]
fn verify_or_revert_with_cargo<H: Host>(
    host: &mut H,
    args: &UnsuppressArgs,
    before: &Plan,
    removed: usize,
    written: Written,
    styler: Styler,
    cargo: &CargoOptions,
) -> crate::Result<i32> {
    verify_with_discovery(host, args, before, removed, written, styler, |selection, shard| {
        crate::discover::plan_for_build(&args.select, selection, shard, cargo, &mut |_| {})
    })
}

fn verify_with_discovery<H: Host>(
    host: &mut H,
    args: &UnsuppressArgs,
    before: &Plan,
    removed: usize,
    written: Written,
    styler: Styler,
    discover: impl FnOnce(&crate::ops::Selection, Option<ShardSlots>) -> crate::Result<Plan>,
) -> crate::Result<i32> {
    let verified = (|| {
        let selection = args.select.selection()?;
        let after = discover(&selection, args.select.partition()?.as_ref().map(Partition::slots))?;

        Ok(crate::fix::verify(&before.mutants, &after.mutants, &BTreeSet::new()))
    })();
    let result = match verified {
        Ok(result) => result,
        Err(cause) => return Err(reverted(&before.root, written, cause)),
    };

    if result.is_clean() {
        writeln!(
            host.error(),
            "{} {} from {}",
            styler.verb("Removed"),
            quantity(removed, "skip directive"),
            quantity(written.len(), "file")
        )?;

        return Ok(EXIT_OK);
    }

    Err(reverted(
        &before.root,
        written,
        error!(
            "removing the directives changed what the run found ({} mutants stopped being suppressed, {} started)",
            result.released.len(),
            result.collateral.len()
        ),
    ))
}

#[cfg(test)]
#[cfg(not(miri))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::fixtures::crate_dir;
    use crate::suppress::Idle;
    use crate::testing::Sink;
    #[cfg(unix)]
    use crate::testing::workdir;

    #[test]
    fn recovered_unparseable_directive_removal_returns_an_error_before_preview_or_publication() {
        let root = Utf8PathBuf::from("in-memory-unparseable-removal");
        let plan = crate::fixtures::plan(Vec::new());
        let removable = Removals::from_iter([("lib.rs".into(), removal("// remove me\npub fn broken("))]);
        let mut host = Sink::default();
        let mut written = Written::default();
        let failure = remove_directives(&mut host, &args(&root, false), &plan, &removable, &mut written).unwrap_err();
        assert!(failure.message().contains("removing the directives would leave"));
        assert!(failure.message().ends_with("lib.rs unparseable"));
        assert!(written.is_empty());
        assert_eq!(host.out.len(), 0);
        assert_eq!(host.err.len(), 0);
    }

    /// The first line of `source` marked for removal, as `sort_out` would have decided it.
    fn removal(source: &str) -> Removal {
        Removal {
            lines: core::iter::once(1).collect(),
            text: source.to_owned(),
        }
    }

    fn args(root: &Utf8PathBuf, apply: bool) -> UnsuppressArgs {
        UnsuppressArgs {
            select: crate::commands::SelectArgs {
                dir: root.clone(),
                ..crate::commands::SelectArgs::default()
            },
            apply,
            allow_dirty: false,
        }
    }

    #[cfg(feature = "system-tests")]
    mod native_acceptance {
        use super::*;

        fn survivor_idle_plan(root: &Utf8PathBuf, text: &str) -> Plan {
            let file = Utf8PathBuf::from("source.rs");
            fs::write(root.join(&file), text).expect("fixture is writable");
            Plan {
                digests: std::iter::once((file.clone(), crate::discover::digest(crate::parse::strip_bom(text).as_bytes()))).collect(),
                idle: vec![Idle {
                    file,
                    line: 1,
                    selectors: "arith".to_owned(),
                    reason: None,
                }],
                ..plan_at(root)
            }
        }

        struct DiagnosticFailure(crate::testing::FlakyHost);

        impl Host for DiagnosticFailure {
            fn output(&mut self) -> impl Write {
                std::io::sink()
            }
            fn error(&mut self) -> impl Write {
                self.0.error()
            }
            fn is_terminal(&self) -> bool {
                false
            }
            fn terminal_width(&self) -> Option<u16> {
                None
            }
        }

        struct Denied;

        impl Write for Denied {
            fn write(&mut self, _bytes: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "preview denied"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl Host for Denied {
            fn output(&mut self) -> impl Write {
                Self
            }
            fn error(&mut self) -> impl Write {
                std::io::sink()
            }
            fn is_terminal(&self) -> bool {
                false
            }
            fn terminal_width(&self) -> Option<u16> {
                None
            }
        }

        #[test]
        fn survivor_unsuppress_entrypoint_propagates_selection_shard_discovery_and_generation_errors() {
            let directory = crate::testing::workdir("unsuppress-entry-errors-");
            let root = Utf8PathBuf::from_path_buf(directory.path().to_owned()).expect("fixture roots are UTF-8");
            let cargo = CargoOptions::default();
            for invalid_selection in [true, false] {
                let mut args = args(&root, false);
                if invalid_selection {
                    args.select.mutators = Some("not.a.mutator".to_owned());
                } else {
                    args.select.shard_count = Some(2);
                }
                unsuppress_with_discovery(&mut Sink::default(), &args, Styler::new(false), &cargo, |_, _| {
                    panic!("invalid selection or shard must fail before discovery")
                })
                .expect_err("invalid request is an ordinary error");
            }
            let args = args(&root, false);
            let failure = unsuppress_with_discovery(&mut Sink::default(), &args, Styler::new(false), &cargo, |_, _| {
                Err(error!("actual discovery failure marker"))
            })
            .expect_err("discovery failures must propagate");
            assert!(failure.to_string().contains("actual discovery failure marker"));
            for missing_generation in [false, true] {
                let failure = unsuppress_with_discovery(&mut Sink::default(), &args, Styler::new(false), &cargo, |_, _| {
                    let mut plan = survivor_idle_plan(&root, "// #[gamma::skip(arith)]\npub struct S;\n");
                    if missing_generation {
                        plan.digests.clear();
                    } else {
                        fs::remove_file(root.join("source.rs")).expect("fixture exists");
                    }
                    Ok(plan)
                })
                .expect_err("missing source or generation cannot be removed");
                assert!(failure.to_string().contains(if missing_generation {
                    "no recorded generation"
                } else {
                    "could not read"
                }));
            }
        }

        #[test]
        fn survivor_unsuppress_preview_and_empty_entrypoints_retain_style_and_each_writer_failure() {
            let directory = crate::testing::workdir("unsuppress-preview-matrix-");
            let root = Utf8PathBuf::from_path_buf(directory.path().to_owned()).expect("fixture roots are UTF-8");
            let args = args(&root, false);
            let cargo = CargoOptions::default();
            let mut host = Sink::default();
            unsuppress_with_discovery(&mut host, &args, Styler::new(true), &cargo, |_, _| Ok(plan_at(&root)))
                .expect("an empty scope succeeds");
            assert!(host.err().contains("\u{1b}["), "{}", host.err());
            assert!(host.err().contains("nothing to remove"));
            unsuppress_with_discovery(
                &mut DiagnosticFailure(crate::testing::FlakyHost::new(0)),
                &args,
                Styler::new(false),
                &cargo,
                |_, _| Ok(plan_at(&root)),
            )
            .expect_err("the empty-scope diagnostic can fail");
            let source = "// #[gamma::skip(arith)]\npub struct S;\n";
            let plan = survivor_idle_plan(&root, source);
            let mut host = Sink::default();
            unsuppress_with_discovery(&mut host, &args, Styler::new(true), &cargo, |_, _| {
                Ok(survivor_idle_plan(&root, source))
            })
            .expect("a preview does not require Git recovery state");
            assert!(host.err().contains("\u{1b}["));
            assert!(host.err().contains("1 skip directive in 1 file would be removed; pass `--apply`"));
            assert!(host.out().contains("-// #[gamma::skip(arith)]"));
            assert_eq!(fs::read_to_string(root.join("source.rs")).expect("source remains"), source);
            unsuppress_with_discovery(
                &mut DiagnosticFailure(crate::testing::FlakyHost::new(0)),
                &args,
                Styler::new(false),
                &cargo,
                |_, _| Ok(survivor_idle_plan(&root, source)),
            )
            .expect_err("the preview diagnostic can fail");
            let (removals, _) = sort_out(&plan).expect("the real generation is unchanged");
            let failure = remove_all(&mut Denied, &args, &plan, &removals).expect_err("preview output PermissionDenied must propagate");
            assert!(failure.to_string().contains("preview denied"));
            unsuppress_with_discovery(&mut Denied, &args, Styler::new(false), &cargo, |_, _| {
                Ok(survivor_idle_plan(&root, source))
            })
            .expect_err("the entrypoint must propagate a failed bulk-removal preview");
        }

        #[test]
        fn survivor_unsuppress_declined_directives_are_styled_reported_and_never_previewed_as_zero_removals() {
            let directory = crate::testing::workdir("unsuppress-declined-matrix-");
            let root = Utf8PathBuf::from_path_buf(directory.path().to_owned()).expect("fixture roots are UTF-8");
            let source = "#[gamma::skip(arith)] pub struct S;\n";
            let mut host = Sink::default();
            unsuppress_with_discovery(
                &mut host,
                &args(&root, false),
                Styler::new(true),
                &CargoOptions::default(),
                |_, _| Ok(survivor_idle_plan(&root, source)),
            )
            .expect("an inline directive is declined");
            assert!(host.err().contains("\u{1b}["));
            assert!(host.err().contains("source.rs:1: skip(arith)"));
            assert!(!host.err().contains("Preview"));
            assert!(!host.err().contains("0 skip directives"));
            let plan = survivor_idle_plan(&root, source);
            let (_, declined) = sort_out(&plan).expect("the source generation matches");
            let mut styled = Sink::default();
            report_declined(&mut styled, &declined, Styler::new(true)).expect("the declined report renders");
            assert!(styled.err().contains("\u{1b}["));
            crate::testing::fails_at_every_line(2, |host| report_declined(host, &declined, Styler::new(false)));
            unsuppress_with_discovery(
                &mut DiagnosticFailure(crate::testing::FlakyHost::new(0)),
                &args(&root, false),
                Styler::new(false),
                &CargoOptions::default(),
                |_, _| Ok(survivor_idle_plan(&root, source)),
            )
            .expect_err("the outer declined-report call must propagate errors");
        }

        #[test]
        fn survivor_unsuppress_validated_removals_reject_a_later_editor_generation_without_claiming_success() {
            let directory = crate::testing::workdir("unsuppress-editor-generation-");
            let root = Utf8PathBuf::from_path_buf(directory.path().to_owned()).expect("fixture roots are UTF-8");
            let original = "// #[gamma::skip(arith)]\npub struct S;\n";
            let plan = survivor_idle_plan(&root, original);
            let (removals, _) = sort_out(&plan).expect("the planned generation matches");
            let edited = "// #[gamma::skip(arith)]\npub struct Changed;\n";
            fs::write(root.join("source.rs"), edited).expect("the editor saves a new generation");
            let mut written = Written::new();
            let failure = remove_directives(&mut Sink::default(), &args(&root, true), &plan, &removals, &mut written)
                .expect_err("a stale removal is not success");
            assert!(
                failure.to_string().contains("changed since the run that planned this edit"),
                "{failure}"
            );
            assert!(written.is_empty());
            assert_eq!(
                fs::read_to_string(root.join("source.rs")).expect("editor generation remains"),
                edited
            );
        }

        #[cfg(any(unix, windows))]
        #[test]
        fn survivor_unsuppress_native_external_directory_links_are_rejected_at_both_publication_guards() {
            let directory = crate::testing::workdir("unsuppress-link-workspace-");
            let external = crate::testing::workdir("unsuppress-link-outside-");
            let root = Utf8PathBuf::from_path_buf(directory.path().to_owned()).expect("fixture paths are UTF-8");
            let outside = Utf8PathBuf::from_path_buf(external.path().to_owned()).expect("fixture paths are UTF-8");
            let source = "// #[gamma::skip(arith)]\npub struct S;\n";
            fs::write(outside.join("source.rs"), source).expect("external fixture is writable");
            let link = root.join("linked");
            #[cfg(windows)]
            {
                let output = std::process::Command::new("cmd.exe")
                    .args(["/c", "mklink", "/J"])
                    .arg(link.as_str().replace('/', "\\"))
                    .arg(outside.as_str().replace('/', "\\"))
                    .output()
                    .expect("Windows supplies cmd.exe");
                assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            }
            #[cfg(unix)]
            std::os::unix::fs::symlink(&outside, &link).expect("the native directory link can be created");
            let relative = Utf8PathBuf::from("linked/source.rs");
            let plan = Plan {
                idle: vec![Idle {
                    file: relative.clone(),
                    line: 1,
                    selectors: "arith".to_owned(),
                    reason: None,
                }],
                digests: std::iter::once((relative, crate::discover::digest(source.as_bytes()))).collect(),
                ..plan_at(&root)
            };
            let (removals, _) = sort_out(&plan).expect("reading an external source does not authorize editing it");
            let mut preview = Sink::default();
            assert!(
                remove_all(&mut preview, &args(&root, false), &plan, &removals)
                    .expect("a preview may read an external source without publishing")
                    .is_empty()
            );
            assert!(preview.out().contains("-// #[gamma::skip(arith)]"));
            let mut written = Written::new();
            let failure = remove_directives(&mut Sink::default(), &args(&root, true), &plan, &removals, &mut written)
                .expect_err("physical publication must reject an external referent");
            assert!(failure.to_string().contains("a source edit"), "{failure}");
            assert!(failure.to_string().contains("outside"), "{failure}");
            assert!(written.is_empty());
            remove_all(&mut Sink::default(), &args(&root, true), &plan, &removals)
                .expect_err("the bulk-edit guard must return, not panic on, external referents");
            assert_eq!(
                fs::read_to_string(outside.join("source.rs")).expect("external bytes remain"),
                source
            );
            #[cfg(windows)]
            fs::remove_dir(&link).expect("remove only the junction, not its external target");
            #[cfg(unix)]
            fs::remove_file(&link).expect("remove only the symbolic link");
        }

        #[test]
        fn survivor_unsuppress_verification_keeps_style_and_reverts_each_preverification_failure() {
            let directory = crate::testing::workdir("unsuppress-verify-provider-");
            let root = Utf8PathBuf::from_path_buf(directory.path().to_owned()).expect("fixture roots are UTF-8");
            let original = "// #[gamma::skip(arith)]\npub struct S;\n";
            let edited = "pub struct S;\n";
            let path = root.join("source.rs");
            for bad_shard in [false, true] {
                fs::write(&path, edited).expect("the removal was published");
                let mut args = args(&root, true);
                if bad_shard {
                    args.select.shard_count = Some(2);
                }
                let written = vec![crate::commands::suppress::WrittenFile::new(
                    path.clone(),
                    original.to_owned(),
                    edited.to_owned(),
                )];
                let failure = verify_with_discovery(
                    &mut Sink::default(),
                    &args,
                    &plan_at(&root),
                    1,
                    written,
                    Styler::new(false),
                    |_, _| {
                        assert!(!bad_shard, "an invalid shard must fail before discovery");
                        Err(error!("verification source read failed"))
                    },
                )
                .expect_err("failed verification must compensate");
                assert!(failure.to_string().contains("reverted"), "{failure}");
                assert_eq!(fs::read_to_string(&path).expect("source restored"), original);
            }
            fs::write(&path, edited).expect("the removal was published");
            let mut host = Sink::default();
            let written = vec![crate::commands::suppress::WrittenFile::new(
                path,
                original.to_owned(),
                edited.to_owned(),
            )];
            verify_with_discovery(
                &mut host,
                &args(&root, true),
                &plan_at(&root),
                1,
                written,
                Styler::new(true),
                |_, _| Ok(plan_at(&root)),
            )
            .expect("an unchanged population verifies");
            assert!(host.err().contains("\u{1b}["));
            assert!(host.err().contains("1 skip directive from 1 file"), "{}", host.err());
            verify_with_discovery(
                &mut DiagnosticFailure(crate::testing::FlakyHost::new(0)),
                &args(&root, true),
                &plan_at(&root),
                0,
                Written::new(),
                Styler::new(false),
                |_, _| Ok(plan_at(&root)),
            )
            .expect_err("the successful-verification diagnostic can fail");
        }

        #[test]
        fn survivor_actual_unsuppress_entrypoints_forward_color_through_real_discovery() {
            let (_directory, root) = crate::fixtures::crate_dir("unsuppress-real-style-", "pub struct S;\n");
            let mut args = args(&root, false);
            args.select.mutators = Some("literal.int_decrement".to_owned());
            let cargo = CargoOptions::default();
            let mut host = Sink::default();
            unsuppress_with_cargo(&mut host, &args, Styler::new(true), &cargo)
                .expect("a real discovered empty mutation population succeeds");
            assert!(host.err().contains("\u{1b}["));
            assert!(host.err().contains("nothing to remove"));
            let mut host = Sink::default();
            verify_or_revert_with_cargo(&mut host, &args, &plan_at(&root), 0, Written::new(), Styler::new(true), &cargo)
                .expect("actual rediscovery retains the empty mutant population");
            assert!(host.err().contains("\u{1b}["));
            assert!(host.err().contains("0 skip directives from 0 files"), "{}", host.err());
        }
    }

    #[test]
    fn a_name_filter_is_rejected_for_unsuppress() {
        let root = Utf8PathBuf::from("a-workspace-that-need-not-exist");
        let mut args = args(&root, false);
        args.select.name_patterns.push(": less: ".to_owned());

        let error = unsuppress_with_cargo(&mut Sink::default(), &args, Styler::new(false), &CargoOptions::default())
            .expect_err("a name filter must not silently change directive cleanup");

        assert!(error.is_usage(), "{error}");
        assert!(error.to_string().contains("--re"), "{error}");
    }

    /// The default has to be the preview, because deleting a directive that was in fact
    /// load-bearing turns a considered decision into a survivor nobody chose to accept.
    #[test]
    fn a_preview_shows_the_removal_and_leaves_the_file_alone() {
        let source = "// #[gamma::skip(arith)]\npub fn f(a: i32) -> bool { a > 1 }\n";
        let (_dir, root) = crate_dir("unsuppress-preview-", source);
        let mut host = Sink::default();

        let code = unsuppress(&mut host, &args(&root, false), Styler::new(false)).expect("preview");

        assert_eq!(code, EXIT_OK);
        assert!(host.out().contains("-// #[gamma::skip(arith)]"), "{}", host.out());
        assert!(host.err().contains("--apply"), "{}", host.err());
        assert_eq!(fs::read_to_string(root.join("src/lib.rs")).expect("source"), source);
    }

    #[test]
    fn applying_removes_the_directive_and_nothing_else() {
        let source = "// #[gamma::skip(arith)]\npub fn f(a: i32) -> bool { a > 1 }\n";
        let (_dir, root) = crate_dir("unsuppress-apply-", source);
        let mut host = Sink::default();

        let code = unsuppress(&mut host, &args(&root, true), Styler::new(false)).expect("apply");

        assert_eq!(code, EXIT_OK);
        assert_eq!(
            fs::read_to_string(root.join("src/lib.rs")).expect("source"),
            "pub fn f(a: i32) -> bool { a > 1 }\n"
        );
        assert!(host.err().contains("Removed 1 skip directive"), "{}", host.err());
    }

    #[cfg(unix)]
    #[test]
    fn applying_refuses_a_source_symlink_whose_referent_is_outside_the_workspace() {
        let source = "// #[gamma::skip(arith)]\npub fn f(a: i32) -> bool { a > 1 }\n";
        let (_workspace, root) = crate_dir("unsuppress-external-link-", source);
        let external = workdir("unsuppress-external-referent-");
        let outside = Utf8PathBuf::from_path_buf(external.path().join("outside.rs")).expect("UTF-8 path");
        let link = root.join("src/lib.rs");

        fs::write(&outside, source).expect("external source");
        fs::remove_file(&link).expect("replace source with link");
        std::os::unix::fs::symlink(outside.as_std_path(), link.as_std_path()).expect("source link");

        let failure = unsuppress(&mut Sink::default(), &args(&root, true), Styler::new(false))
            .expect_err("an external source referent must not be edited");

        assert!(failure.to_string().contains("outside"), "{failure}");
        assert_eq!(fs::read_to_string(&outside).expect("external source"), source);
    }

    /// A BOM is a marker for the whole file, not for the first directive. Removing that directive
    /// must retain the marker before the code that follows, whether the directive was on the first
    /// line or later in the file.
    #[test]
    fn bom_prefixed_files_keep_the_bom_when_removing_first_and_later_directives() {
        for (name, source, expected) in [
            (
                "first",
                "\u{feff}// #[gamma::skip(arith)]\npub fn f(a: i32) -> bool { a > 1 }\n",
                "\u{feff}pub fn f(a: i32) -> bool { a > 1 }\n",
            ),
            (
                "later",
                "\u{feff}//! A crate.\n// #[gamma::skip(arith)]\npub fn f(a: i32) -> bool { a > 1 }\n",
                "\u{feff}//! A crate.\npub fn f(a: i32) -> bool { a > 1 }\n",
            ),
        ] {
            let (_dir, root) = crate_dir(&format!("unsuppress-bom-{name}-"), source);
            let path = root.join("src/lib.rs");
            let mut host = Sink::default();

            let code = unsuppress(&mut host, &args(&root, true), Styler::new(false)).expect("apply");
            let after = fs::read_to_string(path).expect("source");

            assert_eq!(code, EXIT_OK, "{name}");
            assert_eq!(after, expected, "{name}");
            assert_eq!(after.chars().next(), Some(crate::parse::BOM), "{name}: {after:?}");
        }
    }

    #[test]
    fn a_verification_error_restores_every_removed_directive() {
        let original = "// #[gamma::skip(arith)]\npub fn f(a: i32) -> bool { a > 1 }\n";
        let (_dir, root) = crate_dir("unsuppress-verify-error-", original);
        let path = root.join("src/lib.rs");
        let removed = "pub fn f(a: i32) -> bool { a > 1 }\n";
        fs::write(&path, removed).expect("edited");
        let mut args = args(&root, true);
        args.select.mutators = Some("not.a.mutator".to_owned());
        let mut host = Sink::default();

        let failure = verify_or_revert(
            &mut host,
            &args,
            &Plan {
                skipped: Vec::new(),
                digests: crate::HashMap::default(),
                root,
                files: Vec::new(),
                mutants: Vec::new(),
                suppressed: 0,
                idle: Vec::new(),
                sharded_out: 0,
                settled_out: 0,
                reach: crate::HashMap::default(),
                specs: crate::HashMap::default(),
            },
            1,
            vec![super::super::suppress::WrittenFile::new(
                path.clone(),
                original.to_owned(),
                removed.to_owned(),
            )],
            Styler::new(false),
        )
        .expect_err("selection must fail");

        assert!(failure.to_string().contains("every edit has been reverted"), "{failure}");
        assert_eq!(fs::read_to_string(path).expect("restored"), original);
    }

    /// The quiet case. A directive that is still doing its job must not be touched, and the
    /// command must say so rather than printing an empty diff.
    #[test]
    fn a_directive_that_still_suppresses_something_is_left_alone() {
        let source = "// #[gamma::skip(arith)]\npub fn f(a: i32) -> i32 { a + 1 }\n";
        let (_dir, root) = crate_dir("unsuppress-live-", source);
        let mut host = Sink::default();

        let code = unsuppress(&mut host, &args(&root, true), Styler::new(false)).expect("nothing");

        assert_eq!(code, EXIT_OK);
        assert!(host.err().contains("nothing to remove"), "{}", host.err());
        assert_eq!(fs::read_to_string(root.join("src/lib.rs")).expect("source"), source);
    }

    /// A directive sharing its line with code cannot be deleted by deleting the line, and saying
    /// nothing about it would leave the user believing it was gone.
    #[test]
    fn a_directive_that_shares_its_line_is_named_rather_than_removed() {
        let source = "pub fn f(a: i32) -> bool { a > 1 } // #[gamma::skip(arith)]\n";
        let (_dir, root) = crate_dir("unsuppress-declined-", source);
        let mut host = Sink::default();

        let code = unsuppress(&mut host, &args(&root, true), Styler::new(false)).expect("declined");

        assert_eq!(code, EXIT_OK);
        assert!(host.err().contains("by hand"), "{}", host.err());
        assert!(host.err().contains("src/lib.rs:1"), "{}", host.err());
        assert_eq!(fs::read_to_string(root.join("src/lib.rs")).expect("source"), source);
    }

    /// The line numbers have to be applied together, or removing the first shifts the second.
    #[test]
    fn several_directives_in_one_file_are_all_removed() {
        let source =
            "// #[gamma::skip(arith)]\npub fn f(a: i32) -> bool { a > 1 }\n// #[gamma::skip(arith)]\npub fn g(a: i32) -> bool { a < 1 }\n";
        let (_dir, root) = crate_dir("unsuppress-several-", source);
        let mut host = Sink::default();

        let _ = unsuppress(&mut host, &args(&root, true), Styler::new(false)).expect("apply");

        let text = fs::read_to_string(root.join("src/lib.rs")).expect("source");

        assert!(!text.contains("gamma::skip"), "{text}");
        assert!(text.contains("fn f") && text.contains("fn g"), "{text}");
    }

    #[test]
    fn a_declined_directive_is_reported_with_its_place_and_selectors() {
        let idle = Idle {
            file: Utf8PathBuf::from("src/lib.rs"),
            line: 7,
            selectors: "arith".to_owned(),
            reason: None,
        };
        let mut host = Sink::default();

        report_declined(&mut host, &[&idle], Styler::new(false)).expect("note");

        let text = host.err();

        assert!(text.contains("1 skip directive"), "{text}");
        assert!(text.contains("src/lib.rs:7"), "{text}");
        assert!(text.contains("skip(arith)"), "{text}");
    }

    #[test]
    fn nothing_declined_says_nothing() {
        let mut host = Sink::default();

        report_declined(&mut host, &[], Styler::new(false)).expect("note");

        assert!(host.err().is_empty(), "{}", host.err());
    }

    /// The defence in depth, and the one no ordinary tree can reach: a directive reported as idle
    /// cannot change anything by being removed, so the only way to exercise the revert is to hand
    /// the verification a "before" that claims otherwise. If it ever fires for real, the report that
    /// named the directive was wrong, and the tree has to go back exactly as it was.
    #[test]
    fn a_removal_that_changes_what_is_suppressed_puts_every_file_back() {
        let source = "pub fn f(a: i32) -> i32 { a + 1 }\n";
        let (_dir, root) = crate_dir("unsuppress-revert-", source);
        let path = root.join("src/lib.rs");

        fs::write(&path, "pub fn f(a: i32) -> i32 { a - 1 }\n").expect("edited");

        let mut before = crate::discover::plan(
            &crate::commands::SelectArgs {
                dir: root.clone(),
                ..crate::commands::SelectArgs::default()
            },
            &crate::ops::registry::Selection::default_preset(),
            None,
            &mut |_| {},
        )
        .expect("plan");

        // A claim that something was suppressed, which the fresh discovery will not agree with.
        before.mutants[0].suppression = Some(crate::model::Suppression {
            channel: crate::model::Channel::Comment,
            reason: None,
            tag: None,
            line: Some(1),
        });

        let mut host = Sink::default();
        let written = vec![super::super::suppress::WrittenFile::new(
            path.clone(),
            source.to_owned(),
            "pub fn f(a: i32) -> i32 { a - 1 }\n".to_owned(),
        )];
        let error = verify_or_revert(&mut host, &args(&root, true), &before, 1, written, Styler::new(false)).unwrap_err();

        assert!(error.to_string().contains("reverted"), "{error}");
        assert_eq!(fs::read_to_string(&path).expect("source"), source, "the file was not put back");
    }

    /// A plan holding only the root, which is all the removal loop reads out of one.
    fn plan_at(root: &Utf8PathBuf) -> Plan {
        Plan {
            skipped: Vec::new(),
            digests: crate::HashMap::default(),
            root: root.clone(),
            files: Vec::new(),
            mutants: Vec::new(),
            suppressed: 0,
            idle: Vec::new(),
            sharded_out: 0,
            settled_out: 0,
            reach: crate::HashMap::default(),
            specs: crate::HashMap::default(),
        }
    }

    /// The two-file case the compensation exists for. A directive deleted out of the first file by
    /// a command that then failed is the worst of both worlds: the user is told nothing happened,
    /// and the reason somebody wrote that directive is gone from the tree.
    #[test]
    fn a_failure_on_the_second_file_puts_the_first_one_back_byte_for_byte() {
        let source = "// #[gamma::skip(arith)]\npub fn f(a: i32) -> bool { a > 1 }\n";
        let (_dir, root) = crate_dir("unsuppress-rollback-", source);
        let first = root.join("src/lib.rs");
        let original = fs::read(first.as_std_path()).expect("the original bytes");

        // Absent, and named so that it sorts after the first: reading it fails on every platform
        // and for every user, root included.
        let removable: Removals = [
            (Utf8PathBuf::from("src/lib.rs"), removal(source)),
            (Utf8PathBuf::from("src/zzz_gone.rs"), removal(source)),
        ]
        .into_iter()
        .collect();
        let mut host = Sink::default();

        let error = remove_all(&mut host, &args(&root, true), &plan_at(&root), &removable).expect_err("the second file");

        assert!(error.to_string().contains("zzz_gone.rs"), "{error}");
        assert!(error.to_string().contains("every edit has been reverted"), "{error}");
        assert_eq!(
            fs::read(first.as_std_path()).expect("the bytes afterwards"),
            original,
            "the first file was left with its directive removed"
        );
    }

    /// The same loop, with nothing in its way, does rewrite both files — so the test above is
    /// asserting that a rollback happened rather than that the loop never got started.
    #[test]
    fn both_files_are_rewritten_when_nothing_fails() {
        let source = "// #[gamma::skip(arith)]\npub fn f(a: i32) -> bool { a > 1 }\n";
        let (_dir, root) = crate_dir("unsuppress-both-", source);

        fs::write(root.join("src/other.rs"), source).expect("other");

        let removable: Removals = [
            (Utf8PathBuf::from("src/lib.rs"), removal(source)),
            (Utf8PathBuf::from("src/other.rs"), removal(source)),
        ]
        .into_iter()
        .collect();
        let mut host = Sink::default();

        let written = remove_all(&mut host, &args(&root, true), &plan_at(&root), &removable).expect("both files");

        assert_eq!(written.len(), 2);
        assert!(!fs::read_to_string(root.join("src/lib.rs")).expect("lib").contains("gamma::skip"));
        assert!(
            !fs::read_to_string(root.join("src/other.rs"))
                .expect("other")
                .contains("gamma::skip")
        );
    }

    /// A write that cannot be staged leaves the source exactly as it was, rather than truncated:
    /// the injected partial write, standing in for a full disk or a kill between the truncate and
    /// the replacement bytes.
    #[test]
    fn a_write_that_cannot_be_staged_leaves_the_source_untouched() {
        let source = "// #[gamma::skip(arith)]\npub fn f(a: i32) -> bool { a > 1 }\n";
        let (_dir, root) = crate_dir("unsuppress-partial-write-", source);
        let path = root.join("src/lib.rs");
        let original = fs::read(path.as_std_path()).expect("the original bytes");

        let scratch = root.join(".blocked-stage");
        fs::create_dir(scratch.as_std_path()).expect("block the staging file");
        crate::elements::next_scratch_path(scratch);

        let removable: Removals = core::iter::once((Utf8PathBuf::from("src/lib.rs"), removal(source))).collect();
        let mut host = Sink::default();

        let error = remove_all(&mut host, &args(&root, true), &plan_at(&root), &removable).expect_err("the write");

        assert!(error.to_string().contains("lib.rs"), "{error}");
        assert_eq!(
            fs::read(path.as_std_path()).expect("the bytes afterwards"),
            original,
            "a failed write did not leave the source alone"
        );
    }

    /// Validating a line and deleting it are two operations over a file the user may write between
    /// them. A save that shifts the contents by a line turns "delete the directive on line 1" into
    /// "delete line 1", which is now somebody's code. The source generation from discovery is the
    /// binding between the planned directive and that line, so it is checked before removals are
    /// even selected.
    #[test]
    fn a_file_that_changed_since_planning_is_left_alone_rather_than_edited_by_line_number() {
        let source = "// #[gamma::skip(arith)]\npub fn f(a: i32) -> bool { a > 1 }\n";
        let (_dir, root) = crate_dir("unsuppress-shifted-", source);
        let path = root.join("src/lib.rs");
        let mut plan = Plan {
            idle: vec![Idle {
                file: Utf8PathBuf::from("src/lib.rs"),
                line: 1,
                selectors: "arith".to_owned(),
                reason: None,
            }],
            ..plan_at(&root)
        };
        let _recorded = plan.digests.insert(
            Utf8PathBuf::from("src/lib.rs"),
            crate::discover::digest(crate::parse::strip_bom(source).as_bytes()),
        );

        // The user saves the file between discovery and selecting a directive to remove.
        let edited = "//! A crate.\n// #[gamma::skip(arith)]\npub fn f(a: i32) -> bool { a > 1 }\n";
        fs::write(&path, edited).expect("the concurrent save");

        let error = sort_out(&plan).expect_err("the changed file");

        assert!(
            error.to_string().contains("changed since the run that planned this edit"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(&path).expect("the file afterwards"),
            edited,
            "the removal edited a file it had not examined"
        );
    }

    /// An editor can replace an idle directive with a live one without moving its line. Checking
    /// only that the current line is removable would then delete a new suppression and report a
    /// successful no-op verification. The planned source generation rejects the replacement.
    #[test]
    fn a_planned_idle_directive_replaced_with_a_live_one_is_retained() {
        let idle = "// #[gamma::skip(arith)]\npub fn f(a: i32) -> bool { a > 1 }\n";
        let live = "// #[gamma::skip(relational)]\npub fn f(a: i32) -> bool { a > 1 }\n";
        let (_dir, root) = crate_dir("unsuppress-replaced-directive-", idle);
        let path = root.join("src/lib.rs");
        let mut plan = Plan {
            idle: vec![Idle {
                file: Utf8PathBuf::from("src/lib.rs"),
                line: 1,
                selectors: "arith".to_owned(),
                reason: None,
            }],
            ..plan_at(&root)
        };
        let _recorded = plan.digests.insert(
            Utf8PathBuf::from("src/lib.rs"),
            crate::discover::digest(crate::parse::strip_bom(idle).as_bytes()),
        );

        fs::write(&path, live).expect("replacement directive");

        let error = sort_out(&plan).expect_err("the planned directive no longer exists");

        assert!(error.to_string().contains("planned directive was left alone"), "{error}");
        assert_eq!(fs::read_to_string(path).expect("source"), live);
    }

    /// Rechecking after staging closes the remaining interval after line validation: the editor's
    /// new generation wins, and the deletion is reported as a conflict rather than published.
    #[test]
    fn a_save_after_validation_and_before_unsuppress_publication_is_left_alone() {
        let source = "// #[gamma::skip(arith)]\npub fn f(a: i32) -> bool { a > 1 }\n";
        let (_dir, root) = crate_dir("unsuppress-publication-conflict-", source);
        let path = root.join("src/lib.rs");
        let editor = "//! saved by the editor\n// #[gamma::skip(arith)]\npub fn f(a: i32) -> bool { a > 1 }\n".to_owned();
        let editor_path = path.clone();
        let removable: Removals = core::iter::once((Utf8PathBuf::from("src/lib.rs"), removal(source))).collect();

        crate::elements::before_next_publication(move |_| {
            fs::write(editor_path, &editor).expect("the editor save");
        });

        let error = remove_all(&mut Sink::default(), &args(&root, true), &plan_at(&root), &removable)
            .expect_err("the generation changed after validation");

        assert!(
            error.to_string().contains("changed while this command was preparing to publish"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(path).expect("the editor's bytes"),
            "//! saved by the editor\n// #[gamma::skip(arith)]\npub fn f(a: i32) -> bool { a > 1 }\n"
        );
    }

    /// The deletion is visible before syncing its directory can fail. It must be added to the
    /// compensation set first, so an error after the rename restores the directive.
    #[test]
    fn a_post_rename_unsuppress_sync_failure_is_reverted() {
        let source = "// #[gamma::skip(arith)]\npub fn f(a: i32) -> bool { a > 1 }\n";
        let (_dir, root) = crate_dir("unsuppress-sync-failure-", source);
        let path = root.join("src/lib.rs");
        let removable: Removals = core::iter::once((Utf8PathBuf::from("src/lib.rs"), removal(source))).collect();

        crate::elements::fail_next_directory_sync();

        let error =
            remove_all(&mut Sink::default(), &args(&root, true), &plan_at(&root), &removable).expect_err("the post-rename sync fails");

        assert!(error.to_string().contains("injected directory sync failure"), "{error}");
        assert!(error.to_string().contains("every edit has been reverted"), "{error}");
        assert_eq!(fs::read_to_string(path).expect("directive restored"), source);
    }

    /// Deleting a directive deletes the reason somebody wrote it, and an interrupt part-way through
    /// the loop leaves no artifact behind to reconstruct it from. Version control is the journal,
    /// so a file with nothing committed behind it is refused before the first delete.
    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn removing_from_a_file_with_uncommitted_changes_is_refused_before_anything_is_deleted() {
        let source = "// #[gamma::skip(arith)]\npub fn f(a: i32) -> bool { a > 1 }\n";
        let (_dir, root) = crate_dir("unsuppress-dirty-", source);
        let path = root.join("src/lib.rs");

        let started = std::process::Command::new("git")
            .arg("-C")
            .arg(root.as_std_path())
            .args(["init", "--quiet"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();

        if !started.is_ok_and(|status| status.success()) {
            return;
        }

        let removable: Removals = core::iter::once((Utf8PathBuf::from("src/lib.rs"), removal(source))).collect();
        let mut arguments = args(&root, true);

        let error = remove_all(&mut Sink::default(), &arguments, &plan_at(&root), &removable).expect_err("a dirty tree");

        assert!(error.is_usage(), "{error}");
        assert!(error.to_string().contains("--allow-dirty"), "{error}");
        assert_eq!(
            fs::read_to_string(&path).expect("afterwards"),
            source,
            "the refusal still edited the file"
        );

        arguments.allow_dirty = true;

        let _ = remove_all(&mut Sink::default(), &arguments, &plan_at(&root), &removable).expect("the override");

        assert!(!fs::read_to_string(&path).expect("afterwards").contains("gamma::skip"));
    }
}
