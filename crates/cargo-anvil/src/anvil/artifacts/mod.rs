// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The built-in (`anvil`) artifacts, exposed as a registry of functions.
//!
//! Each function returns one [`Artifact`] for one built-in catalog section.
//! A fork overrides a built-in by deriving from the corresponding function via
//! [`Artifact::with_body`], so the artifact's identity and gate are preserved
//! by construction:
//!
//! ```ignore
//! catalog.replace_artifact(artifacts::region::rustfmt().with_body(my_body));
//! catalog.replace_artifact(artifacts::justfile::checks::clippy().with_body(my_recipe));
//! ```
//!
//! This is the single source of truth for the base catalog: both
//! `anvil_artifacts` and downstream forks build on these functions, so the
//! template content and its identity live together with no separate
//! key/content split.

pub mod ado;
pub mod container;
pub mod github;
pub mod instructions;
pub mod justfile;
pub mod region;

use crate::catalog::{Artifact, ComposedHost};

fn root_artifact(template: Artifact) -> Artifact {
    let workspace = crate::workspace::Workspace {
        // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, tag = "equivalent", reason = "Rendering uses only the prefix before /Cargo.toml; any filename without that suffix selects the same repository-root directory.")]
        manifest_relpath: "Cargo.toml".to_owned(),
        members: Vec::new(),
        // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "Workspace rendering depends only on the manifest directory, not whether the manifest declares a workspace table.")]
        has_workspace_table: false,
    };
    let body = workspace.render(template.body());
    template.with_body(body)
}

pub(crate) fn workspace_templates() -> impl Iterator<Item = (Artifact, Artifact)> {
    // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "Each template matches a distinct artifact identity; rendering preserves catalog order and checksum entries are sorted independently.")]
    [
        justfile::entry_template(),
        justfile::impact_template(),
        region::delta_template(),
        github::setup_action_template(),
        ado::setup_step_template(),
    ]
    .into_iter()
    .map(|template| (root_artifact(template.clone()), template))
}

/// The impact-scoping mode a group's CI job runs under -- the word emitted into
/// `export ANVIL_IMPACT=<mode>` in the group's action/step template.
///
/// Impact-scoped PR groups download the `target/anvil/impact` artifact and
/// trust it verbatim (`consume`); release and scheduled groups turn impact `off`.
/// This is the single source of truth for the tier-to-mode policy, shared by
/// both the GitHub and ADO backends (the per-backend `GROUPS` lists remain
/// render inventories, but the *policy* answer lives here once). The match is
/// exhaustive by group and panics on an unrecognized group, so adding a group
/// forces an explicit classification here rather than silently defaulting into
/// `consume` -- which, since `consume` hard-errors on a missing cache
/// (impact.just), would fail the pipeline for an unclassified group instead of
/// scoping it; either way, a missing classification is caught up front, not silent.
#[must_use]
pub(crate) fn impact_mode(group: &str) -> &'static str {
    match group {
        "pr-fast" | "pr-test" | "pr-msrv" | "pr-fuzzing" | "pr-mutants" | "pr-miri" => "consume",
        "pr-release" | "scheduled-test" | "scheduled-advisories" | "scheduled-runtime-analysis" | "scheduled-exhaustive" => "off",
        other => {
            panic!("impact_mode: unclassified group '{other}'; add it to artifacts::impact_mode")
        }
    }
}

/// The full built-in artifact set, in emission order.
#[must_use]
pub(crate) fn anvil_artifacts() -> Vec<Artifact> {
    // The justfiles/anvil/ owned-file tree, the Justfile imports region, the
    // Cargo.toml lint regions (build_plan reconciles the single-crate shape),
    // and the shared-config regions.
    let mut out = vec![
        justfile::entry(),
        instructions::cargo_anvil(),
        instructions::adoption_skill(),
        instructions::update_skill(),
        region::justfile_imports(),
        region::workspace_rust_lints(),
        region::workspace_rustdoc_lints(),
        region::workspace_clippy_lints(),
        region::workspace_spellotron(),
        region::single_crate_rust_lints(),
        region::single_crate_rustdoc_lints(),
        region::single_crate_clippy_lints(),
        region::single_crate_spellotron(),
        region::member_lints(),
        region::deny_advisories(),
        region::deny_licenses(),
        region::deny_bans(),
        region::deny_sources(),
        region::rustfmt(),
        region::delta(),
        region::clippy(),
        region::gitattributes(),
    ];

    out.extend(justfile::headers());
    out.push(justfile::setup::tools());
    out.push(justfile::setup::versions());
    out.push(justfile::helpers::common());
    out.push(justfile::helpers::impact());
    out.push(justfile::checks::impact());
    out.push(justfile::groups::tiers());
    out.push(justfile::helpers::tiers());
    out.push(justfile::setup::tiers());

    // Independently addressable source-template sections for every developer
    // utility, check, and group.
    out.extend(justfile::dev_files());
    out.extend(justfile::check_files());
    out.extend(justfile::group_files());
    out.extend(container::all());

    // Backend files (gated); both backends present, filtered by gate at plan time.
    out.extend(github::all());
    out.extend(ado::all());

    out
}

/// The built-in hosts whose region order is semantic.
///
/// The engine consults this to decide where a region absent from an existing
/// file belongs, and what to seed a missing file with. A host is listed only
/// when its regions genuinely do not commute; everything not listed keeps the
/// default of appending an absent region at end-of-file. See [`ComposedHost`]
/// for what listing one commits the engine to.
#[must_use]
pub(crate) fn composed_hosts() -> Vec<ComposedHost> {
    vec![container::composed_host()]
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::catalog::{Catalog, HostSelector};

    #[test]
    fn every_github_job_ends_with_failure_safe_disk_diagnostics() {
        for artifact in [github::pr_impl_workflow(), github::scheduled_impl_workflow()] {
            let Artifact::OwnedFile(spec) = artifact else {
                panic!("workflow must be a file")
            };
            let body = spec.body.split_once("\njobs:\n").unwrap().1;
            let mut jobs = Vec::new();
            let mut start = None;
            let mut offset = 0;
            for line in body.split_inclusive('\n') {
                if line.starts_with("  ")
                    && !line.starts_with("   ")
                    && line.trim_end().ends_with(':')
                    && let Some(previous) = start.replace(offset)
                {
                    jobs.push(&body[previous..offset]);
                }
                offset += line.len();
            }
            jobs.push(&body[start.expect("workflow contains jobs")..]);
            for job in jobs {
                let final_step = job.rsplit("\n      - ").next().unwrap();
                assert!(final_step.starts_with("name: Report disk usage\n"), "{job}");
                assert!(final_step.contains("if: always()"));
                assert!(final_step.contains("continue-on-error: true"));
                assert!(final_step.contains("\n        run: Get-PSDrive -PSProvider FileSystem | Format-Table -AutoSize"));
            }
        }
    }

    #[test]
    fn ado_disk_diagnostics_follow_hooks_and_artifact_publication() {
        let Artifact::OwnedFile(spec) = ado::job_wrapper() else {
            panic!("wrapper must be a file")
        };
        let report = spec.body.find("displayName: Report disk usage").unwrap();
        assert!(report > spec.body.find("../hooks/after-checks.yml").unwrap());
        assert!(report > spec.body.find("PublishPipelineArtifact@1").unwrap());
        assert!(spec.body[report..].contains("condition: always()"));
        assert!(spec.body[report..].contains("continueOnError: true"));
        let final_step = spec.body.rsplit("\n      - ").next().unwrap();
        assert!(final_step.starts_with("pwsh: |\n"));
        assert!(final_step.contains("Get-PSDrive -PSProvider FileSystem | Format-Table -AutoSize"));
        assert!(final_step.contains("Write-Warning \"Disk usage report unavailable: $_\""));
        assert!(final_step.contains("\n          exit 0\n"));
    }

    /// Catalog authors must compose valid TOML without array-of-table ownership.
    #[cfg_attr(
        miri,
        ignore = "native and cargo-careful retain the full generated-catalog composition scan; focused TOML parser tests preserve Miri coverage"
    )]
    #[test]
    fn toml_regions_compose_for_every_workspace_shape() {
        fn no_arrays(table: &toml_edit::Table) -> bool {
            table
                .iter()
                .all(|(_, item)| !item.is_array_of_tables() && item.as_table().is_none_or(no_arrays))
        }
        for workspace in [false, true] {
            let rendered_workspace = crate::workspace::Workspace {
                manifest_relpath: "Cargo.toml".to_owned(),
                members: Vec::new(),
                has_workspace_table: workspace,
            };
            let mut hosts = std::collections::BTreeMap::<String, String>::new();
            for artifact in anvil_artifacts() {
                let Artifact::Region(spec) = artifact else { continue };
                let host = match spec.host {
                    HostSelector::Path(path)
                        if std::path::Path::new(&path)
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("toml")) =>
                    {
                        path
                    }
                    HostSelector::WorkspaceCargoToml if workspace => "Cargo.toml".into(),
                    HostSelector::SingleCrateCargoToml if !workspace => "Cargo.toml".into(),
                    HostSelector::EachMemberManifest if workspace => "member/Cargo.toml".into(),
                    _ => continue,
                };
                let body = rendered_workspace.render(&spec.body);
                let parsed = body.parse::<toml_edit::DocumentMut>().unwrap();
                assert!(no_arrays(parsed.as_table()), "{} claims an array of tables", spec.id.as_str());
                let text = hosts.entry(host.clone()).or_default();
                text.push_str(&body);
                text.push('\n');
                text.parse::<toml_edit::DocumentMut>()
                    .unwrap_or_else(|error| panic!("{host} catalog composition is invalid: {error}"));
            }
        }
    }

    #[test]
    fn parser_rejects_conflicting_catalog_compositions() {
        for (a, b) in [
            ("[licenses]\nallow = ['MIT']\n", "[licenses]\nconfidence-threshold = 0.93\n"),
            ("lints.rust.unsafe_code = 'deny'\n", "[lints]\nworkspace = true\n"),
        ] {
            format!("{a}{b}").parse::<toml_edit::DocumentMut>().unwrap_err();
        }
        // Reordering duplicate headers cannot make the catalog valid.
        "[licenses]\nconfidence-threshold = 0.93\n[licenses]\nallow = ['MIT']\n"
            .parse::<toml_edit::DocumentMut>()
            .unwrap_err();
        let array = "[[bin]]\nname = 'app'\n".parse::<toml_edit::DocumentMut>().unwrap();
        assert!(
            array["bin"].is_array_of_tables(),
            "array-of-table ownership is deliberately unsupported"
        );
    }

    /// Every composed host must declare exactly the regions the built-in
    /// artifacts target at its path, in the same order.
    ///
    /// The declared order is what decides where a region absent from an
    /// existing file lands, so a region added to a host without being added to
    /// its order would be appended at end-of-file, below the instructions that
    /// depend on it, in a file the engine then refuses. The comparison is
    /// against the built-in set rather than a live catalog, so a fork that adds
    /// its own region does not fail this.
    #[test]
    fn every_composed_host_declares_the_regions_that_target_it() {
        let artifacts = anvil_artifacts();
        for host in composed_hosts() {
            let targeting: Vec<&str> = artifacts
                .iter()
                .filter_map(|artifact| match artifact {
                    Artifact::Region(spec) if spec.host == HostSelector::Path(host.path.to_owned()) => Some(spec.id.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                targeting, host.order,
                "{}: the declared region order must match the regions that target it",
                host.path
            );
        }
    }

    #[test]
    fn impact_mode_classifies_pr_and_scheduled_groups() {
        assert_eq!(impact_mode("pr-fast"), "consume");
        assert_eq!(impact_mode("pr-msrv"), "consume");
        assert_eq!(impact_mode("pr-fuzzing"), "consume");
        assert_eq!(impact_mode("pr-mutants"), "consume");
        assert_eq!(impact_mode("pr-miri"), "consume");
        assert_eq!(impact_mode("scheduled-test"), "off");
        assert_eq!(impact_mode("scheduled-exhaustive"), "off");
    }

    #[test]
    #[should_panic(expected = "unclassified group")]
    fn impact_mode_panics_on_an_unclassified_group() {
        let _ = impact_mode("mystery-group");
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain exhaustive built-in catalog membership; focused catalog mutation and artifact construction remain interpreted"
    )]
    fn every_registry_entry_is_in_the_anvil_catalog() {
        let catalog = Catalog::anvil();
        let present = |artifact: &Artifact| catalog.artifacts().iter().any(|a| a == artifact);

        let singletons = [
            justfile::entry(),
            instructions::cargo_anvil(),
            instructions::adoption_skill(),
            instructions::update_skill(),
            region::justfile_imports(),
            region::workspace_rust_lints(),
            region::workspace_rustdoc_lints(),
            region::workspace_clippy_lints(),
            region::workspace_spellotron(),
            region::single_crate_rust_lints(),
            region::single_crate_rustdoc_lints(),
            region::single_crate_clippy_lints(),
            region::single_crate_spellotron(),
            region::member_lints(),
            region::deny_advisories(),
            region::deny_licenses(),
            region::deny_bans(),
            region::deny_sources(),
            region::rustfmt(),
            region::delta(),
            region::clippy(),
            region::gitattributes(),
            github::setup_action(),
            github::just_problem_matcher(),
            github::run_group_action(),
            github::report_status_action(),
            github::impact_action(),
            github::pr_impl_workflow(),
            github::scheduled_impl_workflow(),
            github::pr_root_workflow(),
            github::scheduled_root_workflow(),
            github::update_root_workflow(),
            github::code_review_skill(),
            github::test_review_rules(),
            ado::setup_step(),
            ado::impact_step(),
            ado::job_wrapper(),
            ado::pr_stages(),
            ado::scheduled_stages(),
            ado::update_stages(),
            ado::custom_pr_stages(),
            ado::custom_scheduled_stages(),
            ado::pr_root_pipeline(),
            ado::scheduled_root_pipeline(),
        ];
        for artifact in &singletons {
            assert!(present(artifact), "registry entry is not in Catalog::anvil(): {artifact:?}");
        }

        for artifact in github::all().iter().chain(ado::all().iter()) {
            assert!(present(artifact), "backend artifact is not in Catalog::anvil(): {artifact:?}");
        }

        let mut recipe_artifacts = vec![
            justfile::setup::tools(),
            justfile::setup::versions(),
            justfile::helpers::common(),
            justfile::helpers::impact(),
            justfile::checks::impact(),
            justfile::groups::tiers(),
            justfile::helpers::tiers(),
            justfile::setup::tiers(),
        ];
        recipe_artifacts.extend(justfile::dev_files());
        recipe_artifacts.extend(justfile::check_files());
        recipe_artifacts.extend(justfile::group_files());
        for artifact in &recipe_artifacts {
            assert!(present(artifact), "split recipe file is not in Catalog::anvil(): {artifact:?}");
        }
        for artifact in container::all() {
            assert!(present(&artifact), "container artifact is not in Catalog::anvil(): {artifact:?}");
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain the generated-marker scan; artifact construction and rendering remain interpreted"
    )]
    fn every_owned_file_identifies_cargo_anvil_as_its_generator() {
        const USER_CUSTOMIZABLE: &[&str] = &[
            ".github/workflows/anvil-pr.yml",
            ".github/workflows/anvil-scheduled.yml",
            ".github/workflows/anvil-update.yml",
            ".pipelines/anvil-pr.yml",
            ".pipelines/anvil-scheduled.yml",
            ".anvil/ado/hooks/before-checks.yml",
            ".anvil/ado/hooks/after-checks.yml",
            ".anvil/ado/custom/pr-stages.yml",
            ".anvil/ado/custom/scheduled-stages.yml",
            ".anvil/ado/steps/job.yml",
        ];
        for artifact in anvil_artifacts() {
            if let Artifact::OwnedFile(spec) = artifact {
                let generated_marker = spec
                    .body
                    .contains("GENERATED BY cargo-anvil. DO NOT EDIT DIRECTLY unless you intend to depart from anvil-provided defaults.");
                let customizable = USER_CUSTOMIZABLE.contains(&spec.path);
                assert!(
                    generated_marker || customizable,
                    "owned file '{}' lacks the generated-content marker",
                    spec.path
                );
                if customizable {
                    assert!(
                        !generated_marker,
                        "user-customizable owned file '{}' must not discourage edits",
                        spec.path
                    );
                }
            }
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain exhaustive built-in path validation; focused catalog path validation remains interpreted"
    )]
    fn justfiles_only_contains_just_recipes() {
        // `CatalogBuilder::build` enforces this for every derived catalog;
        // `Catalog::anvil` is assembled directly from parts, so assert the
        // built-in set satisfies the same invariant.
        for artifact in anvil_artifacts() {
            if let Artifact::OwnedFile(spec) = artifact
                && spec.path.starts_with("justfiles/")
            {
                assert!(
                    std::path::Path::new(spec.path).extension().and_then(|extension| extension.to_str()) == Some("just"),
                    "non-Just artifact must live outside justfiles/: {}",
                    spec.path
                );
            }
        }
        Catalog::anvil()
            .into_builder()
            .build()
            .expect("the built-in catalog must pass the builder's justfiles/ invariant");
    }
}
