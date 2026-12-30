// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used, reason = "panic-on-failure assertions in tests")]

//! Downstream-style engine coverage using only the supported crate-root API.
//! Fixtures are compiled into the executable; no host effects are performed.

#[path = "../examples/support/memory.rs"]
mod memory;

use std::cell::Cell;
use std::path::Path;

use cargo_anvil::artifacts::{ado, github, justfile, region};
use cargo_anvil::{
    Artifact, Backend, Catalog, CliMeta, CommentSyntax, HostSelector, RegionId, RegionSpec, RepositoryEntry, UpdateIo, UpdateOptions,
    update,
};
use memory::MemoryRepository;
use ohno::{AppError, app_err};

const HISTORICAL_HOST: &str = include_str!("fixtures/update-0.20.1/gitattributes");
const HISTORICAL_LOCK: &str = include_str!("fixtures/update-0.20.1/anvil.lock");
const CARGO: &str = include_str!("fixtures/single-crate/Cargo.toml.in");

fn repository() -> MemoryRepository {
    let mut io = MemoryRepository::default();
    io.insert("Cargo.toml", CARGO);
    io
}

fn accept_all_proposals(io: &mut MemoryRepository) {
    let proposals: Vec<_> = io
        .files
        .iter()
        .filter_map(|(path, body)| {
            path.strip_suffix(".anvil-proposed")
                .map(|live| (path.clone(), live.to_owned(), body.clone()))
        })
        .collect();
    for (proposal, live, body) in proposals {
        io.files.remove(&proposal);
        io.insert(&live, &body);
    }
}

#[test]
#[cfg_attr(
    miri,
    ignore = "full-catalog generation and hashing are expensive to interpret; focused engine behavior is covered by Miri-enabled memory tests"
)]
fn zz_emitted_unique_target_gate_is_unscoped_and_validates_registered_tools() {
    let mut io = MemoryRepository::default();
    io.insert(
        "Cargo.toml",
        "[workspace]\nresolver = \"3\"\nmembers = [\"crates/alpha\", \"crates/beta\"]\n\
         \n[workspace.package]\nrust-version = \"1.95\"\n",
    );
    for name in ["alpha", "beta"] {
        io.insert(
            &format!("crates/{name}/Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\nrust-version.workspace = true\n"),
        );
        io.insert(&format!("crates/{name}/src/lib.rs"), "");
    }

    update(&Catalog::anvil(), &UpdateOptions::default(), &mut io).unwrap();

    let checks = &io.files[".anvil/checks.just"];
    let groups = &io.files[".anvil/groups.just"];
    let setup = &io.files[".anvil/setup.just"];

    assert!(
        checks.contains(
            "anvil-unique-target-names: anvil-unique-target-names-validate-prereqs\n    \
             cargo {{ anvil_stable_toolchain_arg }} unique-target-names"
        ),
        "{checks}"
    );
    assert!(
        !checks
            .lines()
            .find(|line| line.starts_with("anvil-unique-target-names:"))
            .unwrap()
            .contains("anvil-impact"),
        "{checks}"
    );
    assert!(
        groups.contains("anvil-pr-fast: anvil-pr-fast-validate-prereqs \\\n    anvil-unique-target-names"),
        "{groups}"
    );
    assert!(
        setup.contains(
            "anvil-unique-target-names-setup installer=\"install\": \
             (anvil-tool-cargo-unique-target-names-install installer) \
             (anvil-tool-cargo-each-install installer)"
        ),
        "{setup}"
    );
    assert!(
        setup.contains(
            "anvil-unique-target-names-validate-prereqs: \
             anvil-tool-cargo-unique-target-names-validate-prereqs \
             anvil-tool-rustc-validate-prereqs anvil-tool-cargo-each-validate-prereqs"
        ),
        "{setup}"
    );
    assert!(setup.contains("cargo_unique_target_names_version := \"0.1.0\""), "{setup}");
}

fn catalog(body: &str) -> Catalog {
    Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::region(RegionSpec {
            host: HostSelector::Path(".gitattributes".to_owned()),
            id: RegionId::new("anvil-gitattributes"),
            body: body.to_owned(),
            syntax: CommentSyntax::Hash,
        }))
        .with_artifact(Artifact::owned_file("owned.just", "new recipe\n"))
        .with_artifact(Artifact::backend_file(Backend::GitHub, ".github/workflows/test.yml", "github\n"))
        .with_artifact(Artifact::backend_file(Backend::Ado, ".azuredevops/test.yml", "ado\n"))
        .build()
        .unwrap()
}

fn upgraded_catalog() -> Catalog {
    catalog("*.rs text eol=lf\n*.sh text eol=lf\n*.ps1 text eol=lf\n")
}

fn workspace_catalog() -> Catalog {
    Catalog::builder(CliMeta::new("anvil"))
        .with_artifact(region::member_lints())
        .with_artifact(Artifact::owned_file("owned.just", "root recipe\n"))
        .build()
        .unwrap()
}

#[test]
fn public_builtin_bodies_are_usable_without_workspace_rendering() {
    let delta = region::delta();
    let doc = delta.body().parse::<toml_edit::DocumentMut>().unwrap();
    assert!(doc["trip_wire_patterns"].as_array().unwrap().iter().all(toml_edit::Value::is_str));
    for artifact in [
        delta,
        justfile::entry(),
        justfile::helpers::impact(),
        github::setup_action(),
        ado::setup_step(),
    ] {
        assert!(!artifact.body().contains("@ANVIL_WORKSPACE_"), "{}", artifact.body());
    }
}

#[test]
fn caller_bodies_preserve_literal_workspace_markers() {
    let literal = "@ANVIL_WORKSPACE_DIR_JSON@ @ANVIL_WORKSPACE_DIR_XML@ @ANVIL_WORKSPACE_CARGO_INPUTS@\n";
    let replacement = format!("trip-wires = ['{}']\n", literal.trim());
    for manifest in ["Cargo.toml", "rust/Cargo.toml"] {
        let mut io = MemoryRepository::default();
        io.insert(manifest, CARGO);
        let catalog = Catalog::builder(CliMeta::new("anvil"))
            .with_artifact(Artifact::owned_file("literal.txt", literal))
            .with_artifact(Artifact::owned_file_section("sections.txt", "literal", literal))
            .with_artifact(region::delta())
            .replace_artifact(region::delta().with_body(&replacement))
            .with_artifact(justfile::entry())
            .build()
            .unwrap();
        let result = update(&catalog, &UpdateOptions::default(), &mut io).unwrap();
        assert!(result.refusals.is_empty(), "{}", result.summary);
        assert_eq!(io.files["literal.txt"], literal);
        assert_eq!(io.files["sections.txt"], literal);
        assert!(io.files[".delta.toml"].contains(&replacement));
        let directory = if manifest == "Cargo.toml" { "." } else { "rust" };
        assert!(io.files[".anvil/anvil.just"].contains(&format!("justfile_directory() / \"{directory}\"")));
        assert!(update(&catalog, &UpdateOptions::default(), &mut io).unwrap().in_sync);
    }
}

#[cfg(unix)]
#[test]
fn nonportable_member_paths_refuse_before_mutation() {
    let mut io = MemoryRepository::default();
    io.insert("Cargo.toml", "[workspace]\nmembers = ['app\\literal']\n");
    io.insert("app\\literal/Cargo.toml", CARGO);
    let before = io.files.clone();
    let error = update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap_err();
    assert!(error.to_string().contains("workspace member manifest"), "{error}");
    assert_eq!(io.files, before);
    assert_eq!(io.mutations, Vec::<String>::new());
}

#[test]
fn nested_spellotron_word_files_are_not_reported_as_unused_migration_leftovers() {
    for (path, text) in [
        (
            "rust/Cargo.toml",
            format!("{CARGO}\n[package.metadata.spellotron.vocabulary]\nword-files = ['../.spelling']\n"),
        ),
        ("rust/spellotron.toml", "[vocabulary]\nword-files = ['../.spelling']\n".to_owned()),
    ] {
        let mut io = MemoryRepository::default();
        io.insert("rust/Cargo.toml", CARGO);
        io.insert(path, &text);
        io.insert(".spelling", "anvil\n");
        let catalog = Catalog::builder(CliMeta::new("anvil"))
            .with_artifact(region::single_crate_spellotron())
            .build()
            .unwrap();
        let result = update(&catalog, &UpdateOptions::default(), &mut io).unwrap();
        assert!(result.refusals.is_empty(), "{}", result.summary);
        assert!(
            !result.notes.iter().any(|note| note.contains("delete .spelling")),
            "{:?}",
            result.notes
        );
    }
}

fn historical() -> MemoryRepository {
    let mut io = repository();
    io.insert(".gitattributes", HISTORICAL_HOST);
    io.insert(".anvil/manifest.toml", HISTORICAL_LOCK);
    io
}

#[test]
fn fresh_generation_selects_only_explicit_backends_and_deduplicates() {
    for (backends, github, ado) in [
        (vec![], false, false),
        (vec![Backend::GitHub], true, false),
        (vec![Backend::Ado], false, true),
        (vec![Backend::Ado, Backend::GitHub, Backend::Ado], true, true),
    ] {
        let mut io = repository();
        let mut options = UpdateOptions::default();
        options.backends = backends;
        let result = update(&upgraded_catalog(), &options, &mut io).unwrap();
        assert!(result.applied);
        assert!(result.has_changes);
        assert!(result.refusals.is_empty(), "{}", result.summary);
        assert_eq!(io.files.contains_key(".github/workflows/test.yml"), github);
        assert_eq!(io.files.contains_key(".azuredevops/test.yml"), ado);
        assert_eq!(result.backends.len(), usize::from(github) + usize::from(ado));
        assert_eq!(io.files["owned.just"], "new recipe\n");
        assert!(io.files[".anvil/manifest.toml"].contains("tool_version = \"1.0.0\""));
        assert!(io.files[".anvil/manifest.toml"].contains("catalog_checksum = \"sha256:"));
    }
}

#[test]
fn nested_single_package_uses_inventory_without_changing_generation_root() {
    let mut io = MemoryRepository::default();
    io.insert("sources/rust/Cargo.toml", CARGO);
    let catalog = Catalog::builder(CliMeta::new("anvil"))
        .with_artifact(Artifact::region(RegionSpec {
            host: HostSelector::SingleCrateCargoToml,
            id: RegionId::new("test-lints"),
            body: "[lints.rust]\nunsafe_code = \"forbid\"\n".to_owned(),
            syntax: CommentSyntax::Hash,
        }))
        .with_artifact(Artifact::owned_file("owned.just", "root recipe\n"))
        .build()
        .unwrap();
    let result = update(&catalog, &UpdateOptions::default(), &mut io).unwrap();
    assert!(result.refusals.is_empty(), "{}", result.summary);
    assert!(io.files["sources/rust/Cargo.toml"].contains("unsafe_code = \"forbid\""));
    assert!(io.files.contains_key("owned.just"));
    assert!(io.files.contains_key(".anvil/manifest.toml"));
    assert!(!io.files.contains_key("Cargo.toml"));
    assert!(update(&catalog, &UpdateOptions::default(), &mut io).unwrap().in_sync);
}

#[test]
fn nested_workspace_keeps_generation_at_repository_root() {
    let workspace = "[workspace]\nresolver = \"3\"\nmembers = [\"crates/*\"]\n";
    let mut io = MemoryRepository::default();
    io.insert("sources/Rust/Cargo.toml", workspace);
    io.insert("sources/Rust/crates/alpha/Cargo.toml", CARGO);
    let before = io.files.clone();
    let catalog = workspace_catalog()
        .into_builder()
        .with_artifact(region::workspace_rust_lints())
        .with_artifact(region::single_crate_rust_lints())
        .with_artifact(region::justfile_imports())
        .with_artifact(justfile::entry())
        .build()
        .unwrap();
    let mut options = UpdateOptions::default();
    options.dry_run = true;
    let dry_run = update(&catalog, &options, &mut io).unwrap();
    assert!(dry_run.has_changes);
    assert_eq!(io.files, before);
    assert_eq!(io.mutations, Vec::<String>::new());

    options.dry_run = false;
    let result = update(&catalog, &options, &mut io).unwrap();
    assert_eq!(result.refusals, Vec::<String>::new());
    assert!(io.files.contains_key(".anvil/manifest.toml"));
    assert!(io.files.contains_key("Justfile"));
    assert!(!io.files.contains_key("Cargo.toml"));
    assert!(!io.files.keys().any(|path| path.starts_with("sources/Rust/.anvil/")));
    assert_eq!(
        io.files[".anvil/anvil.just"]
            .lines()
            .filter(|line| line.starts_with("set working-directory")
                || line.starts_with("anvil_workspace_directory")
                || line.starts_with("anvil_target_directory"))
            .collect::<Vec<_>>(),
        [
            "set working-directory := \"sources/Rust\"",
            "anvil_workspace_directory := justfile_directory() / \"sources/Rust\"",
            "anvil_target_directory := justfile_directory() / \"target\"",
        ]
    );

    let mut root = MemoryRepository::default();
    root.insert("Cargo.toml", workspace);
    root.insert("crates/alpha/Cargo.toml", CARGO);
    update(&catalog, &options, &mut root).unwrap();
    assert_eq!(io.files["sources/Rust/Cargo.toml"], root.files["Cargo.toml"]);
    assert_eq!(
        io.files["sources/Rust/crates/alpha/Cargo.toml"],
        root.files["crates/alpha/Cargo.toml"]
    );
    let generated = io.files.clone();
    assert!(update(&catalog, &options, &mut io).unwrap().in_sync);
    assert_eq!(io.files, generated);
}

#[test]
fn workspace_directory_generation_preserves_adopter_settings_and_migration() {
    let setting = "set working-directory := \".\"\n";
    let recipes = "\n[working-directory: justfile_directory()]\nrepo-probe:\n    @echo root\n\nworkspace-probe:\n    @echo workspace\n";
    let imports = "\n# >>> anvil-managed: anvil-imports\nimport '.anvil/anvil.just'\n# <<< anvil-managed: anvil-imports\n";
    let catalog = Catalog::builder(CliMeta::new("anvil"))
        .with_artifact(region::justfile_imports())
        .with_artifact(justfile::entry())
        .build()
        .unwrap();
    for (manifest, directory, settings) in [
        ("Cargo.toml", ".", vec![]),
        (
            "sources/Rust/Cargo.toml",
            "sources/Rust",
            vec!["set working-directory := \"sources/Rust\""],
        ),
    ] {
        let mut io = MemoryRepository::default();
        io.insert(manifest, CARGO);
        io.insert("Justfile", &format!("{setting}{recipes}"));
        let result = update(&catalog, &UpdateOptions::default(), &mut io).unwrap();
        assert_eq!(result.refusals, Vec::<String>::new());
        assert_eq!(io.files["Justfile"], format!("{setting}{recipes}{imports}"));
        let entry = &io.files[".anvil/anvil.just"];
        assert_eq!(
            entry
                .lines()
                .filter(|line| line.starts_with("set working-directory"))
                .collect::<Vec<_>>(),
            settings
        );
        assert_eq!(
            entry
                .lines()
                .filter(|line| line.starts_with("anvil_workspace_directory") || line.starts_with("anvil_target_directory"))
                .collect::<Vec<_>>(),
            [
                format!("anvil_workspace_directory := justfile_directory() / \"{directory}\""),
                "anvil_target_directory := justfile_directory() / \"target\"".to_owned(),
            ]
        );
        let generated = io.files.clone();
        assert!(update(&catalog, &UpdateOptions::default(), &mut io).unwrap().in_sync);
        assert_eq!(io.files, generated);

        if directory != "." {
            io.insert("Justfile", &format!("{recipes}{imports}"));
            let migrated = io.files.clone();
            assert!(update(&catalog, &UpdateOptions::default(), &mut io).unwrap().in_sync);
            assert_eq!(io.files, migrated);
        }
    }
}

#[test]
fn nested_workspace_root_package_seeds_path_dependency_members() {
    let mut io = MemoryRepository::default();
    io.insert(
        "rust/Cargo.toml",
        &format!(
            "{}\n[workspace]\nmembers = [\"app\"]\n[dependencies]\nutil = {{ path = \"util\" }}\n",
            CARGO.replace("single-crate-fixture", "root")
        ),
    );
    io.insert("rust/app/Cargo.toml", &CARGO.replace("single-crate-fixture", "app"));
    io.insert("rust/util/Cargo.toml", &CARGO.replace("single-crate-fixture", "util"));
    let result = update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap();
    assert!(result.refusals.is_empty(), "{}", result.summary);
    for path in ["rust/Cargo.toml", "rust/app/Cargo.toml", "rust/util/Cargo.toml"] {
        assert!(io.files[path].contains("[lints]\nworkspace = true\n"), "{path}");
    }
    assert!(!io.files.contains_key("Cargo.toml"));
    assert!(update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap().in_sync);
}

#[test]
fn workspace_root_package_without_explicit_members_receives_lints() {
    for manifest in ["Cargo.toml", "rust/Cargo.toml"] {
        let mut io = MemoryRepository::default();
        let dependency = manifest.replace("Cargo.toml", "util/Cargo.toml");
        io.insert(
            manifest,
            &format!("{CARGO}\n[workspace]\n[dependencies]\nutil = {{ path = 'util' }}\n"),
        );
        io.insert(&dependency, "[package]\nname = 'util'\nversion = '0.1.0'\n");
        let result = update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap();
        assert!(result.refusals.is_empty(), "{}", result.summary);
        assert!(io.files[manifest].contains("[lints]\nworkspace = true\n"));
        assert!(io.files[&dependency].contains("[lints]\nworkspace = true\n"));
        assert!(update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap().in_sync);
    }
}

#[test]
fn nested_workspace_discovery_does_not_repeat_member_traversal() {
    let mut io = FailingIo {
        manifests: Some(vec!["rust/Cargo.toml".into(), "rust/app/Cargo.toml".into()]),
        read: Some("rust/app/Cargo.toml".to_owned()),
        read_skip: Cell::new(3),
        ..FailingIo::default()
    };
    io.repository.insert("rust/Cargo.toml", "[workspace]\nmembers = ['app']\n");
    io.repository.insert("rust/app/Cargo.toml", CARGO);
    let result = update(&catalog(""), &UpdateOptions::default(), &mut io).unwrap();
    assert!(result.refusals.is_empty(), "{}", result.summary);
    assert_eq!(
        io.read_skip.get(),
        0,
        "inventory, member expansion, and dependency traversal each read the member once"
    );
}

#[test]
fn nested_repository_git_checks_anchor_diff_collection_at_the_checkout_root() {
    let mut io = MemoryRepository::default();
    io.insert("nested workspace/Cargo.toml", CARGO);
    let catalog = workspace_catalog()
        .into_builder()
        .with_artifact(justfile::helpers::impact())
        .with_artifact(justfile::helpers::checks::mutants_diff())
        .with_artifact(justfile::checks::mutants_diff())
        .build()
        .unwrap();
    update(&catalog, &UpdateOptions::default(), &mut io).unwrap();
    let unsafe_recipe = io.files[".anvil/helpers.just"]
        .lines()
        .find(|line| line.starts_with("_anvil-impact-detect-unsafe diff="))
        .unwrap();
    assert!(
        unsafe_recipe.contains("shell(\"git -C \" + quote(justfile_directory()) + \" diff --find-renames=100% -U99999 "),
        "{unsafe_recipe}"
    );
    assert_eq!(
        io.files[".anvil/checks.just"]
            .lines()
            .find(|line| line.contains("git ") && line.contains("--src-prefix=a/")),
        Some(
            "    {{ skip_prefix }}git -C {{ quote(justfile_directory()) }} diff --src-prefix=a/ --dst-prefix=b/ {{ anvil_mutants_diff_base_arg }} --output={{ anvil_mutants_diff_file_arg }} -- '*.rs' \":(exclude)scripts/publish-gh-release.rs\""
        )
    );
    assert_eq!(
        io.files[".anvil/helpers.just"]
            .lines()
            .find(|line| line.starts_with("anvil_mutants_diff_file :=")),
        Some(
            "anvil_mutants_diff_file := absolute_path(join(justfile_directory(), anvil_mutants_diff_dir)) / (\"anvil-mutants-diff-\" + just_pid() + \".diff\")"
        )
    );
}

#[test]
fn nested_workspace_bootstrap_and_recursive_recipes_preserve_the_selected_roots() {
    let mut io = MemoryRepository::default();
    io.insert("sources/Rust workspace/Cargo.toml", CARGO);
    io.insert("sources/Rust workspace/Justfile", "repository-owned:\n    echo own recipe\n");
    let mut options = UpdateOptions::default();
    options.backends = vec![Backend::GitHub, Backend::Ado];
    let catalog = workspace_catalog()
        .into_builder()
        .with_artifact(github::setup_action())
        .with_artifact(ado::setup_step())
        .with_artifact(justfile::setup::groups::pr_fuzzing())
        .with_artifact(justfile::setup::checks::bolero())
        .with_artifact(justfile::setup::tools())
        .with_artifact(justfile::groups::pr_release())
        .build()
        .unwrap();
    update(&catalog, &options, &mut io).unwrap();
    let setup = &io.files[".anvil/github/actions/setup/action.yml"];
    let cache = setup.split_once("    - name: Restore cargo cache\n").unwrap().1;
    let cache = cache.split("\n    - name:").next().unwrap();
    assert_eq!(cache.matches("hashFiles(").count(), 2);
    for expression in cache.split("hashFiles(").skip(1) {
        let inputs = expression.split_once(')').unwrap().0;
        for root in ["", "sources/", "sources/Rust workspace/"] {
            for name in [".cargo/config", ".cargo/config.toml", "rust-toolchain", "rust-toolchain.toml"] {
                let prefix = if root.is_empty() { "" } else { "./" };
                assert!(inputs.contains(&format!("'{prefix}{root}{name}'")), "{inputs}");
            }
        }
    }
    for step in ["Install checkout Rust toolchain", "Install just"] {
        let body = setup.split_once(&format!("    - name: {step}\n")).unwrap().1;
        let body = body.split("\n    - name:").next().unwrap();
        assert!(body.contains("working-directory: \"sources/Rust workspace\""), "{body}");
    }
    let setup = &io.files[".anvil/ado/steps/setup.yml"];
    assert_eq!(
        setup.lines().find(|line| line.trim_start().starts_with("key:")),
        Some(
            "      key: 'anvil-v5 | \"$(Agent.OS)\" | \"$(Agent.OSArchitecture)\" | \"$(anvil_toolchain_fingerprint)\" | .anvil/setup.just'"
        )
    );
    let fingerprint = setup
        .split("    displayName: anvil setup (fingerprint Cargo inputs)")
        .next()
        .unwrap();
    assert_eq!(
        fingerprint.lines().last(),
        Some("    workingDirectory: \"$(Build.SourcesDirectory)/sources/Rust workspace\"")
    );
    assert_eq!(
        fingerprint
            .lines()
            .filter(|line| line.trim_start().starts_with("foreach"))
            .collect::<Vec<_>>(),
        [
            "        foreach ($root in $roots) {",
            "          foreach ($name in @('rust-toolchain', 'rust-toolchain.toml', '.cargo/config', '.cargo/config.toml')) {",
        ]
    );
    let (_, tools) = setup.split_once("  # Hand everything else off").unwrap();
    let toolchain = setup
        .split_once("  # Bootstrap the workspace-selected compiler before either can invoke Cargo.\n")
        .unwrap()
        .1
        .split_once("    displayName: anvil setup (install checkout Rust toolchain)")
        .unwrap()
        .0;
    let just = setup
        .split_once("    displayName: anvil setup (install checkout Rust toolchain)")
        .unwrap()
        .1;
    let just = just.split_once("    displayName: anvil setup (install just)").unwrap().0;
    assert!(toolchain.contains("rustup toolchain install --profile minimal"), "{toolchain}");
    for step in [toolchain, just] {
        assert!(
            step.contains("workingDirectory: \"$(Build.SourcesDirectory)/sources/Rust workspace\""),
            "{step}"
        );
    }
    assert!(just.contains("cargo install --locked"), "{just}");
    assert!(tools.contains("pwsh: just anvil-setup"), "{tools}");
    let setup = &io.files[".anvil/setup.just"];
    for target in [
        "anvil-tool-cargo-delta-install {{ installer }} anvil-bolero-setup",
        "anvil-tool-cargo-delta-validate-prereqs anvil-bolero-validate-prereqs",
        "_install-tool cargo-bolero",
        "_check-tool cargo-bolero",
    ] {
        let command = setup.lines().find(|line| line.contains(target)).unwrap();
        assert!(command.contains("--justfile {{ quote(justfile()) }}"), "{command}");
    }
    assert!(
        io.files[".anvil/groups.just"].contains("-{{ anvil_just_command }} --justfile {{ quote(justfile()) }} anvil-release-dependencies")
    );
    assert_eq!(
        io.files["sources/Rust workspace/Justfile"],
        "repository-owned:\n    echo own recipe\n"
    );
}

#[test]
fn nested_workspace_cache_inputs_escape_github_expression_strings() {
    let mut io = MemoryRepository::default();
    io.insert("parent's directory/Rust's workspace/Cargo.toml", CARGO);
    let catalog = workspace_catalog()
        .into_builder()
        .with_artifact(github::setup_action())
        .with_artifact(ado::setup_step())
        .build()
        .unwrap();
    let mut options = UpdateOptions::default();
    options.backends = vec![Backend::GitHub, Backend::Ado];
    update(&catalog, &options, &mut io).unwrap();
    let setup = &io.files[".anvil/github/actions/setup/action.yml"];
    for name in [".cargo/config", ".cargo/config.toml", "rust-toolchain", "rust-toolchain.toml"] {
        for directory in ["parent''s directory", "parent''s directory/Rust''s workspace"] {
            assert_eq!(setup.matches(&format!("'./{directory}/{name}'")).count(), 2);
        }
    }
    assert!(
        io.files[".anvil/ado/steps/setup.yml"]
            .contains("@($env:BUILD_SOURCESDIRECTORY, '.', (Join-Path $env:BUILD_SOURCESDIRECTORY 'parent''s directory'))")
    );
}

#[test]
fn nested_workspace_globs_match_literal_bracket_components() {
    let mut io = MemoryRepository::default();
    io.insert("Rust[team]/Cargo.toml", CARGO);
    let catalog = workspace_catalog()
        .into_builder()
        .with_artifact(region::delta())
        .with_artifact(github::setup_action())
        .build()
        .unwrap();
    let mut options = UpdateOptions::default();
    options.backends = vec![Backend::GitHub];
    update(&catalog, &options, &mut io).unwrap();
    let config: toml_edit::DocumentMut = io.files[".delta.toml"].parse().unwrap();
    let patterns = config["trip_wire_patterns"].as_array().unwrap();
    assert!(
        patterns
            .iter()
            .any(|pattern| pattern.as_str() == Some("Rust[[]team]/rust-toolchain.toml"))
    );
    assert!(io.files[".anvil/github/actions/setup/action.yml"].contains("'./Rust[[]team]/rust-toolchain.toml'"));
}

#[test]
fn nested_workspace_includes_automatic_path_dependency_members() {
    for (workspace_dependencies, dependencies) in [
        ("", "[dependencies]\nserde = \"1\"\nutil = { path = \"../util\" }\n"),
        ("", "[build-dependencies]\nutil = { path = \"../util\" }\n"),
        ("", "[dev-dependencies]\nutil = { path = \"../util\" }\n"),
        ("", "[build_dependencies]\nutil = { path = \"../util\" }\n"),
        ("", "[dev_dependencies]\nutil = { path = \"../util\" }\n"),
        ("", "[target.'cfg(unix)'.dependencies]\nutil = { path = \"../util\" }\n"),
        ("", "[target.'cfg(unix)'.build_dependencies]\nutil = { path = \"../util\" }\n"),
        ("", "[target.'cfg(unix)'.dev_dependencies]\nutil = { path = \"../util\" }\n"),
        (
            "",
            "[build-dependencies]\nutil = { path = \"../util\" }\n[build_dependencies]\nignored = { path = \"../missing\" }\n",
        ),
        (
            "",
            "[target.'cfg(unix)'.dev-dependencies]\nutil = { path = \"../util\" }\n[target.'cfg(unix)'.dev_dependencies]\nignored = { path = \"../missing\" }\n",
        ),
        (
            "[workspace.dependencies]\nutil = { path = \"util\" }\n",
            "[target.'cfg(unix)'.build-dependencies]\nutil.workspace = true\n",
        ),
    ] {
        let mut io = MemoryRepository::default();
        io.insert(
            "rust/Cargo.toml",
            &format!("[workspace]\nmembers = [\"app\"]\n{workspace_dependencies}"),
        );
        io.insert(
            "rust/app/Cargo.toml",
            &format!(
                "{}\n{dependencies}",
                CARGO.replace("single-crate-fixture", "app").replace("2024", "2021")
            ),
        );
        io.insert(
            "rust/util/Cargo.toml",
            &format!(
                "{}\n[dependencies]\nsupport = {{ path = \"../support\" }}\n",
                CARGO.replace("single-crate-fixture", "util")
            ),
        );
        io.insert(
            "rust/support/Cargo.toml",
            &format!(
                "{}\n[dev-dependencies]\nutil = {{ path = \"../util\" }}\n",
                CARGO.replace("single-crate-fixture", "support")
            ),
        );
        let result = update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap();
        assert!(result.refusals.is_empty(), "{}", result.summary);
        for manifest in ["rust/app/Cargo.toml", "rust/util/Cargo.toml", "rust/support/Cargo.toml"] {
            assert!(io.files[manifest].contains("[lints]\nworkspace = true\n"), "{manifest}");
        }
        assert!(!io.files.contains_key("Cargo.toml"));
        assert!(update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap().in_sync);
    }
}

#[test]
fn workspace_exclusions_do_not_absorb_independent_packages() {
    for root in ["", "rust/"] {
        let mut io = MemoryRepository::default();
        io.insert(
            &format!("{root}Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"crates/tool\", \"absent\"]\n",
        );
        io.insert(
            &format!("{root}crates/app/Cargo.toml"),
            &format!("{CARGO}\n[dependencies]\ntool = {{ path = \"../tool\" }}\n"),
        );
        io.insert(&format!("{root}crates/tool/Cargo.toml"), CARGO);
        let before = io.files.clone();
        let result = update(&workspace_catalog(), &UpdateOptions::default(), &mut io);
        if root.is_empty() {
            let result = result.unwrap();
            assert!(result.refusals.is_empty(), "{}", result.summary);
            assert!(io.files["crates/app/Cargo.toml"].contains("[lints]\nworkspace = true\n"));
            assert_eq!(io.files["crates/tool/Cargo.toml"], CARGO);
        } else {
            assert_eq!(
                result.unwrap_err().to_string().replace('\\', "/"),
                "multiple Cargo workspaces found; refusing to choose between: rust/Cargo.toml, rust/crates/tool/Cargo.toml"
            );
            assert_eq!(io.files, before);
            assert_eq!(io.mutations, Vec::<String>::new());
        }
    }
}

#[test]
fn workspace_exclusions_preserve_descendant_packages() {
    for (exclude, excluded) in [
        ("vendor", "vendor/util"),
        ("vendor/tree", "vendor/tree/nested/util"),
        ("vendor/[tool]", "vendor/[tool]/util"),
        ("vendor/[", "vendor/[/util"),
    ] {
        let mut io = MemoryRepository::default();
        io.insert(
            "Cargo.toml",
            &format!("[workspace]\nmembers = [\"app\"]\nexclude = [\"{exclude}\"]\n"),
        );
        io.insert(
            "app/Cargo.toml",
            &format!("{CARGO}\n[dependencies]\nutil = {{ path = \"../{excluded}\" }}\nneighbor = {{ path = \"../vendorish\" }}\n"),
        );
        io.insert(&format!("{excluded}/Cargo.toml"), CARGO);
        io.insert("vendorish/Cargo.toml", CARGO);
        let result = update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap();
        assert_eq!(result.refusals, Vec::<String>::new());
        assert_eq!(io.files[&format!("{excluded}/Cargo.toml")], CARGO);
        for manifest in ["app/Cargo.toml", "vendorish/Cargo.toml"] {
            assert_eq!(
                io.files[manifest].parse::<toml_edit::DocumentMut>().unwrap()["lints"]["workspace"].as_bool(),
                Some(true)
            );
        }
        assert!(update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap().in_sync);
    }
}

#[test]
fn nested_workspace_directory_names_are_not_exclusion_globs() {
    let mut io = MemoryRepository::default();
    io.insert("rust[/Cargo.toml", "[workspace]\nmembers = [\"app\"]\nexclude = [\"vendor/[\"]\n");
    io.insert("rust[/app/Cargo.toml", CARGO);
    let result = update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap();
    assert!(result.refusals.is_empty(), "{}", result.summary);
    assert!(io.files["rust[/app/Cargo.toml"].contains("[lints]\nworkspace = true\n"));
}

#[test]
fn nested_workspace_configuration_changes_are_delta_trip_wires() {
    let mut io = MemoryRepository::default();
    io.insert("sources/Rust workspace/Cargo.toml", CARGO);
    let catalog = workspace_catalog()
        .into_builder()
        .with_artifact(region::delta())
        .with_artifact(justfile::helpers::impact())
        .build()
        .unwrap();
    update(&catalog, &UpdateOptions::default(), &mut io).unwrap();
    let delta = io.files[".delta.toml"].parse::<toml_edit::DocumentMut>().unwrap();
    let patterns = delta["trip_wire_patterns"].as_array().unwrap();
    for path in [
        ".cargo/**",
        "rust-toolchain",
        "rust-toolchain.toml",
        "sources/.cargo/**",
        "sources/rust-toolchain",
        "sources/rust-toolchain.toml",
        "sources/Rust workspace/.cargo/**",
        "sources/Rust workspace/rust-toolchain",
        "sources/Rust workspace/rust-toolchain.toml",
        "sources/Rust workspace/clippy.toml",
        "sources/Rust workspace/rustfmt.toml",
        "sources/Rust workspace/unstable-rustfmt.toml",
    ] {
        assert_eq!(patterns.iter().filter(|value| value.as_str() == Some(path)).count(), 1, "{path}");
    }
    let helper = &io.files[".anvil/helpers.just"];
    for directory in ["sources/Rust workspace/", "sources/", ""] {
        for name in ["rust-toolchain", "rust-toolchain.toml"] {
            let check = format!("path_exists(justfile_directory() / \"{directory}{name}\") == \"true\"");
            assert!(helper.contains(&check), "{check}\n{helper}");
        }
    }
}

#[test]
fn explicitly_listed_members_override_ancestor_exclusions() {
    for root in ["", "rust/"] {
        let mut io = MemoryRepository::default();
        io.insert(
            &format!("{root}Cargo.toml"),
            "[workspace]\nmembers = [\"app\", \"vendor/keep\"]\nexclude = [\"vendor\"]\n",
        );
        io.insert(&format!("{root}app/Cargo.toml"), CARGO);
        if root.is_empty() {
            io.insert(
                "app/Cargo.toml",
                &format!("{CARGO}\n[dependencies]\ndrop = {{ path = \"../vendor/drop\" }}\nkeepish = {{ path = \"../vendor/keepish\" }}\n"),
            );
            io.insert("vendor/drop/Cargo.toml", CARGO);
            io.insert("vendor/keepish/Cargo.toml", CARGO);
        }
        io.insert(
            &format!("{root}vendor/keep/Cargo.toml"),
            &format!("{CARGO}\n[dependencies]\nutil = {{ path = \"util\" }}\n"),
        );
        io.insert(&format!("{root}vendor/keep/util/Cargo.toml"), CARGO);
        let result = update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap();
        assert_eq!(result.refusals, Vec::<String>::new());
        for path in ["app", "vendor/keep", "vendor/keep/util"] {
            let manifest = &io.files[&format!("{root}{path}/Cargo.toml")];
            assert_eq!(
                manifest.parse::<toml_edit::DocumentMut>().unwrap()["lints"]["workspace"].as_bool(),
                Some(true)
            );
        }
        if root.is_empty() {
            for path in ["vendor/drop", "vendor/keepish"] {
                assert_eq!(io.files[&format!("{path}/Cargo.toml")], CARGO);
            }
        }
        assert!(update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap().in_sync);
    }
}

#[test]
fn nested_workspace_members_can_be_siblings_within_the_repository() {
    for pattern in ["../shared", "../shared/*"] {
        let mut io = MemoryRepository::default();
        io.insert("rust/Cargo.toml", &format!("[workspace]\nmembers = [\"{pattern}\"]\n"));
        let (member, workspace) = if pattern.ends_with("/*") {
            ("shared/member/Cargo.toml", "../../rust")
        } else {
            ("shared/Cargo.toml", "../rust")
        };
        io.insert(member, &format!("{CARGO}workspace = \"{workspace}\"\n"));
        let result = update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap();
        assert!(result.refusals.is_empty(), "{}", result.summary);
        assert!(io.files[member].contains("[lints]\nworkspace = true\n"));
        assert!(!io.files.contains_key("rust/shared/Cargo.toml"));
        assert!(update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap().in_sync);
    }
}

#[test]
fn nested_workspace_members_cannot_escape_the_repository() {
    let mut io = MemoryRepository::default();
    io.insert("rust/Cargo.toml", "[workspace]\nmembers = [\"../../outside\"]\n");
    let before = io.files.clone();
    let error = update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap_err();
    assert_eq!(
        error.to_string().replace('\\', "/"),
        "workspace path escapes the repository: rust/../../outside"
    );
    assert_eq!(io.files, before);
    assert_eq!(io.mutations, Vec::<String>::new());
}

#[test]
fn nested_workspace_dependency_and_exclusion_errors_do_not_mutate() {
    for (workspace, member, dependency, expected) in [
        (
            "exclude = false\n",
            CARGO.to_owned(),
            None,
            Some("[workspace] `exclude` must be an array"),
        ),
        (
            "exclude = [false]\n",
            CARGO.to_owned(),
            None,
            Some("`exclude` entries must be strings"),
        ),
        ("", "not = [valid TOML".to_owned(), None, None),
        (
            "",
            format!("{CARGO}\n[dependencies]\nutil = {{ path = \"../util\" }}\n"),
            None,
            Some("path dependency manifest is missing: rust/util/Cargo.toml"),
        ),
        (
            "",
            format!("{CARGO}\n[dependencies]\nutil = {{ path = \"../util\" }}\n"),
            Some("not = [valid TOML"),
            None,
        ),
        (
            "",
            format!("{CARGO}\n[dependencies]\nutil.workspace = true\n"),
            None,
            Some("inherited dependency 'util' is missing from [workspace.dependencies]"),
        ),
    ] {
        let mut io = MemoryRepository::default();
        io.insert("rust/Cargo.toml", &format!("[workspace]\nmembers = [\"member\"]\n{workspace}"));
        io.insert("rust/member/Cargo.toml", &member);
        if let Some(dependency) = dependency {
            io.insert("rust/util/Cargo.toml", dependency);
        }
        let before = io.files.clone();
        let error = update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap_err();
        if let Some(expected) = expected {
            assert_eq!(error.message().replace('\\', "/"), expected);
        } else {
            assert_eq!(
                error.find_source::<toml_edit::TomlError>().unwrap().to_string(),
                dependency
                    .unwrap_or(&member)
                    .parse::<toml_edit::DocumentMut>()
                    .unwrap_err()
                    .to_string()
            );
        }
        assert_eq!(io.files, before);
        assert_eq!(io.mutations, Vec::<String>::new());
    }
}

#[test]
fn external_path_dependencies_do_not_become_members() {
    let mut io = MemoryRepository::default();
    io.insert("rust/Cargo.toml", "[workspace]\nmembers = [\"member\"]\n");
    io.insert(
        "rust/member/Cargo.toml",
        &format!("{CARGO}\n[dependencies]\noutside = {{ path = \"../../../outside\" }}\n"),
    );
    let result = update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap();
    assert!(result.refusals.is_empty(), "{}", result.summary);
    assert_eq!(
        io.files["rust/member/Cargo.toml"].parse::<toml_edit::DocumentMut>().unwrap()["lints"]["workspace"].as_bool(),
        Some(true)
    );
    assert!(!io.files.keys().any(|path| path.contains("outside")));
}

#[test]
fn automatic_path_members_respect_explicit_workspace_ownership() {
    for (owner, belongs) in [("..", true), ("../other", false)] {
        let mut io = MemoryRepository::default();
        io.insert("rust/Cargo.toml", "[workspace]\nmembers = [\"member\"]\n");
        io.insert(
            "rust/member/Cargo.toml",
            &format!("{CARGO}\n[dependencies]\nutil = {{ path = \"../util\" }}\n"),
        );
        io.insert("rust/util/Cargo.toml", &format!("{CARGO}workspace = \"{owner}\"\n"));
        let result = update(&workspace_catalog(), &UpdateOptions::default(), &mut io);
        if belongs {
            assert_eq!(result.unwrap().refusals, Vec::<String>::new());
            assert_eq!(
                io.files["rust/util/Cargo.toml"].parse::<toml_edit::DocumentMut>().unwrap()["lints"]["workspace"].as_bool(),
                Some(true)
            );
        } else {
            assert_eq!(
                result.unwrap_err().to_string().replace('\\', "/"),
                "multiple Cargo workspaces found; refusing to choose between: rust/Cargo.toml, rust/util/Cargo.toml"
            );
            assert_eq!(io.mutations, Vec::<String>::new());
        }
    }
}

#[test]
fn independent_nested_workspaces_fail_without_writes() {
    for (first, second, members) in [
        (
            "[workspace]\nmembers = [\"member\"]\n",
            "[workspace]\nmembers = [\"member\"]\n",
            &["first/member", "second/member"][..],
        ),
        ("[workspace]\nmembers = [\"member\"]\n", CARGO, &["first/member"][..]),
        (CARGO, CARGO, &[][..]),
    ] {
        let mut io = MemoryRepository::default();
        io.insert("first/Cargo.toml", first);
        io.insert("second/Cargo.toml", second);
        for member in members {
            io.insert(&format!("{member}/Cargo.toml"), CARGO);
        }
        let before = io.files.clone();
        let error = update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap_err();
        assert_eq!(
            error.to_string().replace('\\', "/"),
            "multiple Cargo workspaces found; refusing to choose between: first/Cargo.toml, second/Cargo.toml"
        );
        assert_eq!(io.files, before);
        assert_eq!(io.mutations, Vec::<String>::new());
    }
}

#[test]
fn repository_scoped_checks_quote_paths_outside_the_nested_workspace() {
    let mut io = MemoryRepository::default();
    io.insert("nested workspace/Cargo.toml", CARGO);
    let catalog = workspace_catalog()
        .into_builder()
        .with_artifact(justfile::checks::release_candidates())
        .with_artifact(justfile::checks::release_dependencies())
        .with_artifact(justfile::checks::spellcheck())
        .with_artifact(justfile::checks::license_headers())
        .with_artifact(justfile::groups::pr_release())
        .build()
        .unwrap();
    update(&catalog, &UpdateOptions::default(), &mut io).unwrap();
    assert_eq!(
        io.files[".anvil/checks.just"]
            .lines()
            .filter(|line| {
                line.starts_with("    cargo")
                    && (line.contains(" ark release-candidates --output")
                        || line.contains(" ark release-dependencies --candidates")
                        || line.contains(" spellotron "))
            })
            .collect::<Vec<_>>(),
        [
            "    cargo {{ anvil_stable_toolchain_arg }} ark release-candidates --output {{ quote(anvil_release_candidates_file) }}",
            "    cargo {{ anvil_stable_toolchain_arg }} ark release-dependencies --candidates {{ quote(anvil_release_candidates_file) }} --registry crates-io",
            "    cargo spellotron --no-user-config check {{ quote(justfile_directory()) }}",
        ]
    );
    assert_eq!(
        io.files[".anvil/checks.just"]
            .lines()
            .find(|line| line.starts_with("    cargo") && line.contains(" heather ")),
        Some(
            "    cargo each --workspace --once -- cargo {{ anvil_stable_toolchain_arg }} heather {{ if path_exists(justfile_directory() / \".cargo-heather.toml\") == \"true\" { \"--project-dir \" + quote(justfile_directory()) } else { \"\" } }}"
        )
    );
}

#[test]
fn nested_predecessor_installations_are_refused_before_any_mutation() {
    let catalog = workspace_catalog();
    let mut predecessor = repository();
    update(&catalog, &UpdateOptions::default(), &mut predecessor).unwrap();
    for manifest in [".anvil/manifest.toml", ".anvil.lock"] {
        let mut io = MemoryRepository::default();
        for (path, text) in &predecessor.files {
            if path != ".anvil/manifest.toml" {
                io.insert(&format!("sources/rust/{path}"), text);
            }
        }
        io.insert(
            &format!("sources/rust/{manifest}"),
            if manifest == ".anvil.lock" {
                HISTORICAL_LOCK
            } else {
                &predecessor.files[".anvil/manifest.toml"]
            },
        );
        let before = io.files.clone();
        for dry_run in [false, true] {
            for force in [false, true] {
                let mut options = UpdateOptions::default();
                options.dry_run = dry_run;
                options.force = force;
                let error = update(&catalog, &options, &mut io).unwrap_err();
                assert_eq!(
                    error.to_string().replace('\\', "/"),
                    format!(
                        "existing workspace-local Anvil ownership at sources/rust/{manifest}; \
                         refusing to create a second generated tree at the Git repository root. \
                         Preserve user edits and retire the workspace-local generated files and \
                         managed regions recorded by that manifest. Then remove the workspace-local \
                         .anvil/manifest.toml and .anvil.lock if present before rerunning. No files were changed."
                    )
                );
                assert_eq!(io.files, before);
                assert_eq!(io.mutations, Vec::<String>::new());
            }
        }
    }
}

#[test]
fn unchanged_historical_region_upgrades_and_preserves_surrounding_content() {
    for newline in ["\n", "\r\n"] {
        let mut io = historical();
        io.insert(".gitattributes", &HISTORICAL_HOST.replace("\r\n", "\n").replace('\n', newline));
        let result = update(&upgraded_catalog(), &UpdateOptions::default(), &mut io).unwrap();
        assert!(result.refusals.is_empty(), "{}", result.summary);
        assert!(result.summary.contains("Will update: 1 item(s)"), "{}", result.summary);
        let expected = "*.png binary\n\n# >>> anvil-managed: anvil-gitattributes\n*.rs text eol=lf\n*.sh text eol=lf\n*.ps1 text eol=lf\n# <<< anvil-managed: anvil-gitattributes\n\n# repository-owned suffix\n";
        assert_eq!(io.files[".gitattributes"], expected.replace('\n', newline));
        assert_ne!(io.files[".anvil/manifest.toml"], HISTORICAL_LOCK);
        let generated = io.files.clone();
        let again = update(&upgraded_catalog(), &UpdateOptions::default(), &mut io).unwrap();
        assert!(again.in_sync, "{}", again.summary);
        assert!(!again.has_changes);
        assert_eq!(io.files, generated);
    }
}

#[test]
fn edited_historical_region_is_refused_not_overwritten() {
    let mut io = historical();
    let edited = HISTORICAL_HOST.replace("*.rs text eol=lf", "*.rs -text");
    io.insert(".gitattributes", &edited);
    let result = update(&upgraded_catalog(), &UpdateOptions::default(), &mut io).unwrap();
    assert!(!result.in_sync);
    assert!(!result.refusals.is_empty(), "{}", result.summary);
    assert_eq!(io.files[".gitattributes"], edited);
    assert!(io.files[".anvil/manifest.toml"].contains("b91854c7f0e6d14c74751f607d2c0e3dfcefef55f5178bbafae59d47e577aa1a"));
    assert_eq!(io.files["owned.just"], "new recipe\n");
}

#[test]
fn preexisting_and_customized_owned_files_are_preserved_with_real_proposals() {
    let mut preexisting = repository();
    preexisting.insert("owned.just", "host recipe\n");
    update(&upgraded_catalog(), &UpdateOptions::default(), &mut preexisting).unwrap();
    assert_eq!(preexisting.files["owned.just"], "host recipe\n");
    assert_eq!(preexisting.files["owned.just.anvil-proposed"], "new recipe\n");

    let mut io = repository();
    let old = Catalog::builder(CliMeta::new("anvil"))
        .with_artifact(Artifact::owned_file("owned.just", "old recipe\n"))
        .build()
        .unwrap();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.insert("owned.just", "customized recipe\n");
    update(&upgraded_catalog(), &UpdateOptions::default(), &mut io).unwrap();
    assert_eq!(io.files["owned.just"], "customized recipe\n");
    assert_eq!(io.files["owned.just.anvil-proposed"], "new recipe\n");
    let repeat = update(&upgraded_catalog(), &UpdateOptions::default(), &mut io).unwrap();
    assert!(repeat.in_sync, "{}", repeat.summary);
}

#[test]
fn zz_customized_recipe_files_defer_coupled_recipe_updates() {
    let recipe_catalog = |version: &str, suffix: &str| {
        let mut builder = Catalog::builder(CliMeta::new("anvil")).version(version);
        for path in [
            ".anvil/checks.just",
            ".anvil/groups.just",
            ".anvil/helpers.just",
            ".anvil/setup.just",
        ] {
            builder = builder.with_artifact(Artifact::owned_file(path, format!("{path} {suffix}\n")));
        }
        builder.build().unwrap()
    };

    let old = recipe_catalog("1.0.0", "old");
    let new = recipe_catalog("2.0.0", "new");
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.files.remove(".anvil/checks.just");
    io.insert(".anvil/Checks.just", "customized checks\n");

    let result = update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert!(result.summary.contains("Will propose: 4 item(s)"), "{}", result.summary);
    assert!(
        result
            .notes
            .iter()
            .any(|note| note.contains("Review and accept the generated .anvil-proposed files together")),
        "{:?}",
        result.notes
    );
    assert_eq!(io.files[".anvil/Checks.just"], "customized checks\n");
    for path in [".anvil/groups.just", ".anvil/helpers.just", ".anvil/setup.just"] {
        assert_eq!(io.files[path], format!("{path} old\n"));
    }
    assert_eq!(io.files[".anvil/Checks.just.anvil-proposed"], ".anvil/checks.just new\n");
    for path in [".anvil/groups.just", ".anvil/helpers.just", ".anvil/setup.just"] {
        assert_eq!(io.files[&format!("{path}.anvil-proposed")], format!("{path} new\n"));
    }

    io.files.remove(".anvil/Checks.just");
    let released = update(&new, &UpdateOptions::default(), &mut io).unwrap();
    assert!(released.has_changes, "{}", released.summary);
    for path in [
        ".anvil/checks.just",
        ".anvil/groups.just",
        ".anvil/helpers.just",
        ".anvil/setup.just",
    ] {
        let body = io
            .files
            .iter()
            .find_map(|(actual, body)| actual.eq_ignore_ascii_case(path).then_some(body))
            .unwrap_or_else(|| {
                panic!(
                    "missing regenerated recipe file {path}: files={:?}, summary={}, mutations={:?}",
                    io.files.keys(),
                    released.summary,
                    io.mutations
                )
            });
        assert_eq!(body, &format!("{path} new\n"));
    }
}

#[test]
fn zz_first_adoption_refuses_partial_customized_recipe_set_without_writes() {
    let catalog = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "generated checks\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "generated groups\n"))
        .with_artifact(Artifact::owned_file(".anvil/helpers.just", "generated helpers\n"))
        .with_artifact(Artifact::owned_file(".anvil/setup.just", "generated setup\n"))
        .build()
        .unwrap();
    let mut io = repository();
    io.insert(".anvil/checks.just", "customized checks\n");

    let before = io.files.clone();
    let error = update(&catalog, &UpdateOptions::default(), &mut io).unwrap_err();

    assert!(
        error
            .to_string()
            .contains("cannot safely adopt a partial customized .anvil recipe set"),
        "{error}"
    );
    assert_eq!(io.files, before);
}

#[test]
fn zz_missing_recipe_file_is_proposed_while_other_recipe_updates_are_deferred() {
    let recipe_catalog = |version: &str, suffix: &str| {
        let mut builder = Catalog::builder(CliMeta::new("anvil")).version(version);
        for path in [
            ".anvil/checks.just",
            ".anvil/groups.just",
            ".anvil/helpers.just",
            ".anvil/setup.just",
        ] {
            builder = builder.with_artifact(Artifact::owned_file(path, format!("{path} {suffix}\n")));
        }
        builder.build().unwrap()
    };

    let old = recipe_catalog("1.0.0", "old");
    let new = recipe_catalog("2.0.0", "new");
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/checks.just", "customized checks\n");
    io.insert(".anvil/setup.just", "customized setup\n");
    io.files.remove(".anvil/groups.just");

    update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert_eq!(io.files[".anvil/checks.just"], "customized checks\n");
    assert_eq!(io.files[".anvil/setup.just"], "customized setup\n");
    assert!(!io.files.contains_key(".anvil/groups.just"));
    for path in [".anvil/groups.just", ".anvil/helpers.just", ".anvil/setup.just"] {
        if path == ".anvil/helpers.just" {
            assert_eq!(io.files[path], format!("{path} old\n"));
        }
        assert_eq!(io.files[&format!("{path}.anvil-proposed")], format!("{path} new\n"));
    }

    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    assert_eq!(io.files[".anvil/checks.just"], "customized checks\n");
    assert_eq!(io.files[".anvil/setup.just"], "customized setup\n");
    assert!(!io.files.contains_key(".anvil/groups.just"));
    assert_eq!(io.files[".anvil/groups.just.anvil-proposed"], ".anvil/groups.just new\n");

    io.files.remove(".anvil/checks.just");
    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    assert!(!io.files.contains_key(".anvil/checks.just"));
    assert!(!io.files.contains_key(".anvil/groups.just"));
    assert_eq!(io.files[".anvil/setup.just"], "customized setup\n");
}

#[test]
fn zz_newly_introduced_recipe_file_is_proposed_with_tracked_customized_update() {
    let old = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file(".anvil/anvil.just", "import checks groups helpers\n"))
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks old\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups\n"))
        .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers\n"))
        .build()
        .unwrap();
    let new = Catalog::builder(CliMeta::new("anvil"))
        .version("2.0.0")
        .with_artifact(Artifact::owned_file(".anvil/anvil.just", "import checks groups helpers setup\n"))
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks new\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups\n"))
        .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers\n"))
        .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup new\n"))
        .build()
        .unwrap();
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/checks.just", "customized checks\n");

    update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert_eq!(io.files[".anvil/checks.just"], "customized checks\n");
    assert_eq!(io.files[".anvil/anvil.just"], "import checks groups helpers\n");
    assert_eq!(io.files[".anvil/anvil.just.anvil-proposed"], "import checks groups helpers setup\n");
    assert!(!io.files.contains_key(".anvil/setup.just"));
    assert_eq!(io.files[".anvil/setup.just.anvil-proposed"], "setup new\n");
}

#[test]
fn zz_customized_recipe_proposal_without_sibling_writes_adds_no_deferral_note() {
    let recipe_catalog = |version: &str, checks: &str| {
        Catalog::builder(CliMeta::new("anvil"))
            .version(version)
            .with_artifact(Artifact::owned_file(".anvil/anvil.just", "entrypoint\n"))
            .with_artifact(Artifact::owned_file(".anvil/checks.just", checks))
            .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups\n"))
            .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers\n"))
            .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup\n"))
            .build()
            .unwrap()
    };
    let old = recipe_catalog("1.0.0", "checks old\n");
    let new = recipe_catalog("2.0.0", "checks new\n");
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/checks.just", "customized checks\n");

    let result = update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert_eq!(io.files[".anvil/checks.just"], "customized checks\n");
    assert_eq!(io.files[".anvil/checks.just.anvil-proposed"], "checks new\n");
    assert!(result.notes.is_empty(), "{:?}", result.notes);
}

#[test]
fn zz_dismissed_customized_proposal_settles_but_keeps_later_siblings_held() {
    let recipe_catalog = |version: &str, checks: &str, groups: &str| {
        Catalog::builder(CliMeta::new("anvil"))
            .version(version)
            .with_artifact(Artifact::owned_file(".anvil/checks.just", checks))
            .with_artifact(Artifact::owned_file(".anvil/groups.just", groups))
            .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers\n"))
            .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup\n"))
            .build()
            .unwrap()
    };
    let old = recipe_catalog("1.0.0", "checks old\n", "groups old\n");
    let proposed = recipe_catalog("2.0.0", "checks new\n", "groups old\n");
    let later = recipe_catalog("3.0.0", "checks new\n", "groups later\n");
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/checks.just", "customized checks\n");

    update(&proposed, &UpdateOptions::default(), &mut io).unwrap();
    io.files.remove(".anvil/checks.just.anvil-proposed");
    let settled = update(&proposed, &UpdateOptions::default(), &mut io).unwrap();
    assert!(settled.in_sync, "{}", settled.summary);
    assert!(!io.files.contains_key(".anvil/checks.just.anvil-proposed"));

    update(&later, &UpdateOptions::default(), &mut io).unwrap();
    assert_eq!(io.files[".anvil/groups.just"], "groups old\n");
    assert_eq!(io.files[".anvil/groups.just.anvil-proposed"], "groups later\n");
}

#[test]
fn zz_restoring_last_generated_content_releases_the_deferred_set() {
    let recipe_catalog = |version: &str, suffix: &str| {
        Catalog::builder(CliMeta::new("anvil"))
            .version(version)
            .with_artifact(Artifact::owned_file(".anvil/checks.just", format!("checks {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/groups.just", format!("groups {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/helpers.just", format!("helpers {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/setup.just", format!("setup {suffix}\n")))
            .build()
            .unwrap()
    };
    let old = recipe_catalog("1.0.0", "old");
    let new = recipe_catalog("2.0.0", "new");
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/checks.just", "customized checks\n");
    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/checks.just", "checks old\n");

    update(&new, &UpdateOptions::default(), &mut io).unwrap();

    for path in ["checks.just", "groups.just", "helpers.just", "setup.just"] {
        assert!(io.files[&format!(".anvil/{path}")].contains("new"));
    }
    let settled = update(&new, &UpdateOptions::default(), &mut io).unwrap();
    assert!(settled.in_sync, "{}", settled.summary);
}

#[test]
fn zz_deferred_recipe_entry_point_keeps_retired_import_live_and_tracked() {
    let old = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file(".anvil/anvil.just", "import extra\n"))
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks old\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups\n"))
        .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers\n"))
        .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup\n"))
        .with_artifact(Artifact::owned_file(".anvil/extra.just", "extra\n"))
        .with_artifact(Artifact::owned_file(".anvil/extra.txt", "extra text\n"))
        .with_artifact(Artifact::owned_file("outside.just", "outside\n"))
        .build()
        .unwrap();
    let new = Catalog::builder(CliMeta::new("anvil"))
        .version("2.0.0")
        .with_artifact(Artifact::owned_file(".anvil/anvil.just", "no extra import\n"))
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks new\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups\n"))
        .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers\n"))
        .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup\n"))
        .build()
        .unwrap();
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/checks.just", "customized checks\n");

    update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert_eq!(io.files[".anvil/anvil.just"], "import extra\n");
    assert_eq!(io.files[".anvil/anvil.just.anvil-proposed"], "no extra import\n");
    assert_eq!(io.files[".anvil/extra.just"], "extra\n");
    assert!(io.files[".anvil/manifest.toml"].contains("\".anvil/extra.just\""));
    assert!(!io.files.contains_key(".anvil/extra.txt"));
    assert!(!io.files.contains_key("outside.just"));
}

#[test]
fn zz_missing_recipe_file_regenerates_when_no_coupled_update_is_pending() {
    let catalog = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups\n"))
        .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers\n"))
        .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup\n"))
        .build()
        .unwrap();
    let mut io = repository();
    update(&catalog, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/checks.just", "customized checks\n");
    io.files.remove(".anvil/groups.just");

    let result = update(&catalog, &UpdateOptions::default(), &mut io).unwrap();

    assert_eq!(io.files[".anvil/checks.just"], "customized checks\n");
    assert_eq!(io.files[".anvil/groups.just"], "groups\n");
    assert!(!io.files.contains_key(".anvil/groups.just.anvil-proposed"));
    assert!(result.notes.is_empty(), "{:?}", result.notes);
}

#[test]
fn zz_accepted_customized_recipe_proposal_settles_and_releases_later_regeneration() {
    let recipe_catalog = |version: &str, suffix: &str| {
        Catalog::builder(CliMeta::new("anvil"))
            .version(version)
            .with_artifact(Artifact::owned_file(".anvil/checks.just", format!("checks {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/groups.just", format!("groups {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers\n"))
            .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup\n"))
            .build()
            .unwrap()
    };
    let old = recipe_catalog("1.0.0", "old");
    let new = recipe_catalog("2.0.0", "new");
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/checks.just", "customized checks old\n");

    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    for path in ["checks.just", "groups.just"] {
        let proposal = io.files.remove(&format!(".anvil/{path}.anvil-proposed")).unwrap();
        io.insert(&format!(".anvil/{path}"), &proposal);
    }
    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/checks.just", "checks new\nrepository customization\n");
    let settled = update(&new, &UpdateOptions::default(), &mut io).unwrap();
    assert!(settled.in_sync, "{}", settled.summary);

    io.files.remove(".anvil/groups.just");
    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    assert_eq!(io.files[".anvil/groups.just"], "groups new\n");
    assert!(!io.files.contains_key(".anvil/groups.just.anvil-proposed"));
}

#[test]
fn zz_accepted_recipe_set_advances_without_same_version_rerun() {
    let recipe_catalog = |version: &str, suffix: &str| {
        Catalog::builder(CliMeta::new("anvil"))
            .version(version)
            .with_artifact(Artifact::owned_file(".anvil/anvil.just", format!("entry {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/checks.just", format!("checks {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/groups.just", format!("groups {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/helpers.just", format!("helpers {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/setup.just", format!("setup {suffix}\n")))
            .build()
            .unwrap()
    };
    let old = recipe_catalog("1.0.0", "old");
    let proposed = recipe_catalog("2.0.0", "proposed");
    let next = recipe_catalog("3.0.0", "next");
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/checks.just", "customized checks\n");

    update(&proposed, &UpdateOptions::default(), &mut io).unwrap();
    for path in ["anvil.just", "checks.just", "groups.just", "helpers.just", "setup.just"] {
        let proposal = io.files.remove(&format!(".anvil/{path}.anvil-proposed")).unwrap();
        io.insert(&format!(".anvil/{path}"), &proposal);
    }

    update(&next, &UpdateOptions::default(), &mut io).unwrap();

    for path in ["anvil.just", "checks.just", "groups.just", "helpers.just", "setup.just"] {
        assert!(io.files[&format!(".anvil/{path}")].contains("next"));
        assert!(!io.files.contains_key(&format!(".anvil/{path}.anvil-proposed")));
    }
}

#[test]
fn zz_dismissed_recipe_proposals_do_not_release_incompatible_writes() {
    let recipe_catalog = |version: &str, suffix: &str| {
        Catalog::builder(CliMeta::new("anvil"))
            .version(version)
            .with_artifact(Artifact::owned_file(".anvil/anvil.just", format!("entry {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/checks.just", format!("checks {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/groups.just", format!("groups {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/helpers.just", format!("helpers {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/setup.just", format!("setup {suffix}\n")))
            .build()
            .unwrap()
    };
    let old = recipe_catalog("1.0.0", "old");
    let new = recipe_catalog("2.0.0", "new");
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    for path in ["checks.just", "groups.just", "setup.just"] {
        io.insert(&format!(".anvil/{path}"), &format!("customized {path}\n"));
    }

    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    io.files.retain(|path, _| !path.ends_with(".anvil-proposed"));
    io.files.remove(".anvil/groups.just");
    update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert!(!io.files.contains_key(".anvil/groups.just"));
    assert_eq!(io.files[".anvil/groups.just.anvil-proposed"], "groups new\n");
    assert_eq!(io.files[".anvil/checks.just"], "customized checks.just\n");
    assert_eq!(io.files[".anvil/setup.just"], "customized setup.just\n");
}

#[test]
fn zz_missing_deferred_file_without_proposal_remains_unaccepted() {
    let old = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks old\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups old\n"))
        .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers old\n"))
        .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup old\n"))
        .build()
        .unwrap();
    let new = Catalog::builder(CliMeta::new("anvil"))
        .version("2.0.0")
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks new\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups new\n"))
        .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers new\n"))
        .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup new\n"))
        .build()
        .unwrap();
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/checks.just", "customized checks\n");
    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    io.files.remove(".anvil/groups.just");
    io.files.remove(".anvil/groups.just.anvil-proposed");

    update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert!(!io.files.contains_key(".anvil/groups.just"));
    assert_eq!(io.files[".anvil/groups.just.anvil-proposed"], "groups new\n");
}

#[test]
fn zz_arbitrary_edit_does_not_accept_a_deferred_proposal() {
    let old = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks old\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups old\n"))
        .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers old\n"))
        .build()
        .unwrap();
    let new = Catalog::builder(CliMeta::new("anvil"))
        .version("2.0.0")
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks new\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups new\n"))
        .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers new\n"))
        .with_artifact(Artifact::owned_file(".anvil/setup.just", "merged setup\n"))
        .build()
        .unwrap();
    let next = Catalog::builder(CliMeta::new("anvil"))
        .version("3.0.0")
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks next\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups next\n"))
        .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers next\n"))
        .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup next\n"))
        .build()
        .unwrap();
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/checks.just", "customized checks\n");
    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/setup.just", "merged setup\nrepository customization\n");
    io.files.remove(".anvil/setup.just.anvil-proposed");

    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    let settled = update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert_eq!(io.files[".anvil/setup.just"], "merged setup\nrepository customization\n");
    assert_eq!(io.files[".anvil/setup.just.anvil-proposed"], "merged setup\n");
    assert!(!settled.in_sync, "{}", settled.summary);

    update(&next, &UpdateOptions::default(), &mut io).unwrap();
    assert_eq!(io.files[".anvil/setup.just"], "merged setup\nrepository customization\n");
    assert_eq!(io.files[".anvil/setup.just.anvil-proposed"], "setup next\n");
}

#[test]
fn zz_hold_restores_missing_tracked_recipe_when_its_template_is_unchanged() {
    let old = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file(".anvil/anvil.just", "entry old\n"))
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks old\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups old\n"))
        .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers unchanged\n"))
        .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup old\n"))
        .build()
        .unwrap();
    let new = Catalog::builder(CliMeta::new("anvil"))
        .version("2.0.0")
        .with_artifact(Artifact::owned_file(".anvil/anvil.just", "entry new\n"))
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks new\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups new\n"))
        .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers unchanged\n"))
        .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup new\n"))
        .build()
        .unwrap();
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/checks.just", "customized checks\n");
    io.files.remove(".anvil/helpers.just");

    update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert_eq!(io.files[".anvil/helpers.just"], "helpers unchanged\n");
    assert!(!io.files.contains_key(".anvil/helpers.just.anvil-proposed"));
    assert_eq!(io.files[".anvil/groups.just"], "groups old\n");
    assert_eq!(io.files[".anvil/groups.just.anvil-proposed"], "groups new\n");
}

#[test]
fn zz_held_recipe_retirement_keeps_container_recipe_and_inputs_together() {
    let mut old_builder = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file(".anvil/anvil.just", "entry old\n"))
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks old\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups old\n"))
        .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers old\n"))
        .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup old\n"));
    for artifact in cargo_anvil::artifacts::container::all() {
        old_builder = old_builder.with_artifact(artifact);
    }
    old_builder = old_builder.with_artifact(Artifact::region(RegionSpec {
        host: HostSelector::Path("other.conf".to_owned()),
        id: RegionId::new("other"),
        body: "other body\n".to_owned(),
        syntax: CommentSyntax::Hash,
    }));
    let old = old_builder.build().unwrap();
    let new = Catalog::builder(CliMeta::new("anvil"))
        .version("2.0.0")
        .with_artifact(Artifact::owned_file(".anvil/anvil.just", "entry new\n"))
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks new\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups new\n"))
        .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers new\n"))
        .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup new\n"))
        .build()
        .unwrap();
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/checks.just", "customized checks\n");

    update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert!(io.files.contains_key(".anvil/container.just"));
    assert!(io.files.contains_key(".anvil/container/Dockerfile.dockerignore"));
    assert!(io.files[".anvil/container/Dockerfile"].contains("FROM "));
    assert!(io.files.get("other.conf").is_none_or(|text| !text.contains("other body")));
}

#[test]
fn zz_container_regions_retire_when_the_recipe_set_is_not_held() {
    let mut old_builder = Catalog::builder(CliMeta::new("anvil")).version("1.0.0");
    for artifact in cargo_anvil::artifacts::container::all() {
        old_builder = old_builder.with_artifact(artifact);
    }
    let old = old_builder.build().unwrap();
    let new = Catalog::builder(CliMeta::new("anvil")).version("2.0.0").build().unwrap();
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    assert!(io.files[".anvil/container/Dockerfile"].contains("FROM "));

    update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert!(
        io.files
            .get(".anvil/container/Dockerfile")
            .is_none_or(|text| !text.contains("FROM "))
    );
}

#[test]
fn zz_retired_case_renamed_file_is_not_confused_with_missing_live_alias() {
    let old = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file("Jobs/CI.just", "retired\n"))
        .with_artifact(Artifact::owned_file("jobs/keep.txt", "keep\n"))
        .build()
        .unwrap();
    let new = Catalog::builder(CliMeta::new("anvil"))
        .version("2.0.0")
        .with_artifact(Artifact::owned_file("jobs/ci.just", "live\n"))
        .with_artifact(Artifact::owned_file("jobs/keep.txt", "keep\n"))
        .build()
        .unwrap();
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    let retired = io.files.remove("Jobs/CI.just").unwrap();
    io.insert("Jobs/ci.just", &retired);

    update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert!(!io.files.contains_key("Jobs/ci.just"));
    assert_eq!(io.files["jobs/ci.just"], "live\n");
}

#[test]
fn zz_case_renamed_customized_recipe_keeps_matching_proposal_hold() {
    let recipe_catalog = |version: &str, suffix: &str| {
        Catalog::builder(CliMeta::new("anvil"))
            .version(version)
            .with_artifact(Artifact::owned_file(".anvil/checks.just", format!("checks {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/groups.just", format!("groups {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers\n"))
            .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup\n"))
            .build()
            .unwrap()
    };
    let old = recipe_catalog("1.0.0", "old");
    let new = recipe_catalog("2.0.0", "new");
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/checks.just", "customized checks\n");
    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/groups.just", "groups new\n");
    io.files.remove(".anvil/groups.just.anvil-proposed");
    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    let checks = io.files.remove(".anvil/checks.just").unwrap();
    io.insert(".anvil/Checks.just", &checks);
    io.insert(".anvil/CHECKS.just.anvil-proposed", "stale proposal\n");
    io.files.remove(".anvil/groups.just");
    let mut io = FailingIo {
        repository: io,
        read: Some(".anvil/CHECKS.just.anvil-proposed".to_owned()),
        ..FailingIo::default()
    };

    update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert_eq!(io.repository.files[".anvil/groups.just"], "groups new\n");
    assert!(!io.repository.files.contains_key(".anvil/groups.just.anvil-proposed"));
}

#[test]
fn zz_retiring_one_of_two_case_distinct_owned_files_removes_only_that_file() {
    let old = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file(".anvil/CI.just", "upper\n"))
        .with_artifact(Artifact::owned_file(".anvil/ci.just", "lower\n"))
        .build()
        .unwrap();
    let new = Catalog::builder(CliMeta::new("anvil"))
        .version("2.0.0")
        .with_artifact(Artifact::owned_file(".anvil/ci.just", "lower\n"))
        .build()
        .unwrap();
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();

    update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert!(!io.files.contains_key(".anvil/CI.just"));
    assert_eq!(io.files[".anvil/ci.just"], "lower\n");
}

#[test]
fn zz_retiring_case_distinct_file_does_not_replace_survivors_exact_checksum() {
    let old = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file(".anvil/CI.just", "upper\n"))
        .with_artifact(Artifact::owned_file(".anvil/ci.just", "lower\n"))
        .build()
        .unwrap();
    let new = Catalog::builder(CliMeta::new("anvil"))
        .version("2.0.0")
        .with_artifact(Artifact::owned_file(".anvil/ci.just", "lower\n"))
        .build()
        .unwrap();
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/ci.just", "upper\n");
    io.files.remove(".anvil/CI.just");

    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    let repeat = update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert!(repeat.in_sync, "{}", repeat.summary);
    assert_eq!(io.files[".anvil/ci.just"], "upper\n");
    assert!(!io.files.contains_key(".anvil/ci.just.anvil-proposed"));
}

#[test]
fn zz_missing_nested_case_distinct_survivor_does_not_alias_retired_file() {
    let old = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file("Jobs/ci.just", "upper\n"))
        .with_artifact(Artifact::owned_file("jobs/ci.just", "lower\n"))
        .build()
        .unwrap();
    let new = Catalog::builder(CliMeta::new("anvil"))
        .version("2.0.0")
        .with_artifact(Artifact::owned_file("jobs/ci.just", "lower\n"))
        .build()
        .unwrap();
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.insert("jobs/keep.txt", "");
    io.files.remove("jobs/ci.just");

    let result = update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert!(
        !io.files.contains_key("Jobs/ci.just"),
        "files={:?}, summary={}, mutations={:?}",
        io.files,
        result.summary,
        io.mutations
    );
    assert_eq!(io.files["jobs/ci.just"], "lower\n");
}

#[test]
fn zz_parent_case_rename_does_not_alias_distinct_retired_file() {
    let old = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file("Area/Jobs/ci.just", "upper\n"))
        .with_artifact(Artifact::owned_file("Area/jobs/ci.just", "lower\n"))
        .build()
        .unwrap();
    let new = Catalog::builder(CliMeta::new("anvil"))
        .version("2.0.0")
        .with_artifact(Artifact::owned_file("Area/jobs/ci.just", "lower\n"))
        .build()
        .unwrap();
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    let upper = io.files.remove("Area/Jobs/ci.just").unwrap();
    io.insert("AREA/Jobs/ci.just", &upper);
    io.files.remove("Area/jobs/ci.just");
    io.insert("AREA/jobs/keep.txt", "");

    let result = update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert!(
        !io.files.contains_key("AREA/Jobs/ci.just"),
        "files={:?}, summary={}, mutations={:?}",
        io.files,
        result.summary,
        io.mutations
    );
    assert_eq!(io.files["AREA/jobs/ci.just"], "lower\n");
}

#[test]
fn zz_missing_case_renamed_file_transfers_checksum_to_live_path() {
    let old = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks old\n"))
        .with_artifact(Artifact::owned_file(".anvil/Groups.just", "groups old\n"))
        .build()
        .unwrap();
    let new = Catalog::builder(CliMeta::new("anvil"))
        .version("2.0.0")
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks new\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups new\n"))
        .build()
        .unwrap();
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/checks.just", "customized checks\n");
    io.files.remove(".anvil/Groups.just");

    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    assert!(!io.files.contains_key(".anvil/groups.just"));
    assert_eq!(io.files[".anvil/groups.just.anvil-proposed"], "groups new\n");
    assert!(io.files[".anvil/manifest.toml"].contains("\".anvil/groups.just\""));
    assert!(!io.files[".anvil/manifest.toml"].contains("\".anvil/Groups.just\""));

    io.files.remove(".anvil/checks.just");
    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    let repeat = update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert!(repeat.in_sync, "{}", repeat.summary);
    assert_eq!(io.files[".anvil/groups.just"], "groups new\n");
}

#[test]
fn zz_restored_missing_case_renamed_recipe_releases_the_hold() {
    let old = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks old\n"))
        .with_artifact(Artifact::owned_file(".anvil/Groups.just", "groups old\n"))
        .build()
        .unwrap();
    let new = Catalog::builder(CliMeta::new("anvil"))
        .version("2.0.0")
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks new\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups new\n"))
        .build()
        .unwrap();
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/checks.just", "customized checks\n");
    io.files.remove(".anvil/Groups.just");
    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/groups.just", "groups old\n");
    io.files.remove(".anvil/checks.just");

    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    let settled = update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert!(settled.in_sync, "{}", settled.summary);
    assert_eq!(io.files[".anvil/checks.just"], "checks new\n");
    assert_eq!(io.files[".anvil/groups.just"], "groups new\n");
}

#[test]
fn zz_case_rename_alias_handling_continues_to_later_retirements() {
    let old = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file(".anvil/Groups.just", "groups\n"))
        .with_artifact(Artifact::owned_file("retired.txt", "retired\n"))
        .build()
        .unwrap();
    let new = Catalog::builder(CliMeta::new("anvil"))
        .version("2.0.0")
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups\n"))
        .build()
        .unwrap();
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.files.remove(".anvil/Groups.just");

    update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert_eq!(io.files[".anvil/groups.just"], "groups\n");
    assert!(!io.files.contains_key("retired.txt"));
}

#[test]
fn zz_case_distinct_customized_recipe_proposals_settle_independently() {
    let old = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file(".anvil/Checks.just", "upper old\n"))
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "lower old\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups old\n"))
        .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers old\n"))
        .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup old\n"))
        .build()
        .unwrap();
    let new = Catalog::builder(CliMeta::new("anvil"))
        .version("2.0.0")
        .with_artifact(Artifact::owned_file(".anvil/Checks.just", "upper new\n"))
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "lower new\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups new\n"))
        .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers new\n"))
        .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup new\n"))
        .build()
        .unwrap();
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/Checks.just", "customized upper\n");
    io.insert(".anvil/checks.just", "customized lower\n");

    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    io.files.remove(".anvil/Checks.just.anvil-proposed");
    io.files.remove(".anvil/checks.just.anvil-proposed");
    for path in ["groups.just", "helpers.just", "setup.just"] {
        let proposal = io.files.remove(&format!(".anvil/{path}.anvil-proposed")).unwrap();
        io.insert(&format!(".anvil/{path}"), &proposal);
    }
    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    let settled = update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert!(settled.in_sync, "{}", settled.summary);
    assert_eq!(io.files[".anvil/Checks.just"], "customized upper\n");
    assert_eq!(io.files[".anvil/checks.just"], "customized lower\n");
    assert!(!io.files.contains_key(".anvil/Checks.just.anvil-proposed"));
    assert!(!io.files.contains_key(".anvil/checks.just.anvil-proposed"));
}

#[test]
fn zz_deferred_only_case_rename_retires_the_old_spelling() {
    let first = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks one\n"))
        .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers one\n"))
        .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup one\n"))
        .build()
        .unwrap();
    let proposed = Catalog::builder(CliMeta::new("anvil"))
        .version("2.0.0")
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks two\n"))
        .with_artifact(Artifact::owned_file(".anvil/Groups.just", "groups two\n"))
        .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers two\n"))
        .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup two\n"))
        .build()
        .unwrap();
    let renamed = Catalog::builder(CliMeta::new("anvil"))
        .version("3.0.0")
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks three\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups three\n"))
        .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers three\n"))
        .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup three\n"))
        .build()
        .unwrap();
    let mut io = repository();
    update(&first, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/checks.just", "customized checks\n");
    update(&proposed, &UpdateOptions::default(), &mut io).unwrap();
    let proposal = io.files.remove(".anvil/Groups.just.anvil-proposed").unwrap();
    io.insert(".anvil/groups.just", &format!("{proposal}repository customization\n"));

    update(&renamed, &UpdateOptions::default(), &mut io).unwrap();

    let manifest = &io.files[".anvil/manifest.toml"];
    assert!(manifest.contains("path = \".anvil/groups.just\""), "{manifest}");
    assert!(!manifest.contains("path = \".anvil/Groups.just\""), "{manifest}");
    assert_eq!(io.files[".anvil/groups.just.anvil-proposed"], "groups three\n");
}

#[test]
fn zz_retiring_missing_old_casing_preserves_live_customized_proposal_state() {
    let old = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file(".anvil/Checks.just", "retired upper\n"))
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks old\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups old\n"))
        .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers old\n"))
        .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup old\n"))
        .build()
        .unwrap();
    let new = Catalog::builder(CliMeta::new("anvil"))
        .version("2.0.0")
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks new\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups new\n"))
        .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers new\n"))
        .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup new\n"))
        .build()
        .unwrap();
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.files.remove(".anvil/Checks.just");
    io.insert(".anvil/checks.just", "customized checks\n");

    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    for path in ["groups.just", "helpers.just", "setup.just"] {
        let proposal = io.files.remove(&format!(".anvil/{path}.anvil-proposed")).unwrap();
        io.insert(&format!(".anvil/{path}"), &proposal);
    }
    io.files.remove(".anvil/checks.just.anvil-proposed");
    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    let settled = update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert!(settled.in_sync, "{}", settled.summary);
    assert_eq!(io.files[".anvil/checks.just"], "customized checks\n");
    assert!(!io.files.contains_key(".anvil/checks.just.anvil-proposed"));
}

#[test]
fn zz_unrelated_missing_live_file_does_not_alias_retired_file() {
    let old = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file("old.txt", "old\n"))
        .build()
        .unwrap();
    let new = Catalog::builder(CliMeta::new("anvil"))
        .version("2.0.0")
        .with_artifact(Artifact::owned_file("new.txt", "new\n"))
        .build()
        .unwrap();
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.files.remove("old.txt");

    let result = update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert!(result.summary.contains("Will remove: 1 item(s)"), "{}", result.summary);
    assert_eq!(io.files["new.txt"], "new\n");
}

#[test]
fn zz_present_case_alias_does_not_match_missing_only_retirement_path() {
    let old = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file("Jobs/ci.just", "old\n"))
        .build()
        .unwrap();
    let new = Catalog::builder(CliMeta::new("anvil"))
        .version("2.0.0")
        .with_artifact(Artifact::owned_file("jobs/ci.just", "new\n"))
        .build()
        .unwrap();
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.files.remove("Jobs/ci.just");
    io.insert("Jobs/keep.txt", "");
    io.insert("jobs/ci.just", "new\n");

    let result = update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert!(result.summary.contains("Will remove: 1 item(s)"), "{}", result.summary);
    assert_eq!(io.files["jobs/ci.just"], "new\n");
}

#[test]
fn zz_folded_live_basename_does_not_delete_customized_file() {
    let old = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file("Jobs/ci.just", "lower\n"))
        .with_artifact(Artifact::owned_file("Jobs/CI.just", "upper\n"))
        .build()
        .unwrap();
    let new = Catalog::builder(CliMeta::new("anvil"))
        .version("2.0.0")
        .with_artifact(Artifact::owned_file("jobs/ci.just", "lower\n"))
        .build()
        .unwrap();
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    io.files.remove("Jobs/ci.just");
    io.insert("Jobs/CI.just", "lower\n");

    update(&new, &UpdateOptions::default(), &mut io).unwrap();

    assert_eq!(io.files["Jobs/CI.just"], "lower\n");
}

#[test]
fn zz_case_only_recipe_rename_does_not_stall_later_same_version_regeneration() {
    let recipe_catalog = |version: &str, suffix: &str| {
        Catalog::builder(CliMeta::new("anvil"))
            .version(version)
            .with_artifact(Artifact::owned_file(".anvil/checks.just", format!("checks {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/groups.just", format!("groups {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers\n"))
            .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup\n"))
            .build()
            .unwrap()
    };
    let old = recipe_catalog("1.0.0", "old");
    let new = recipe_catalog("2.0.0", "new");
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    let groups = io.files.remove(".anvil/groups.just").unwrap();
    io.insert(".anvil/Groups.just", &groups);

    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    io.insert(".anvil/checks.just", "customized checks\n");
    io.files.remove(".anvil/Groups.just");
    update(&new, &UpdateOptions::default(), &mut io).unwrap();

    let groups = io
        .files
        .iter()
        .find_map(|(path, body)| path.eq_ignore_ascii_case(".anvil/groups.just").then_some(body))
        .expect("same-version regeneration must restore the case-only renamed recipe");
    assert_eq!(groups, "groups new\n");
    assert!(
        !io.files
            .keys()
            .any(|path| path.eq_ignore_ascii_case(".anvil/groups.just.anvil-proposed"))
    );
}

#[test]
fn zz_held_case_only_recipe_rename_retains_checksum_until_release() {
    let recipe_catalog = |version: &str, suffix: &str| {
        Catalog::builder(CliMeta::new("anvil"))
            .version(version)
            .with_artifact(Artifact::owned_file(".anvil/checks.just", format!("checks {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/groups.just", format!("groups {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/helpers.just", "helpers\n"))
            .with_artifact(Artifact::owned_file(".anvil/setup.just", "setup\n"))
            .build()
            .unwrap()
    };
    let old = recipe_catalog("1.0.0", "old");
    let new = recipe_catalog("2.0.0", "new");
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    let groups = io.files.remove(".anvil/groups.just").unwrap();
    io.insert(".anvil/Groups.just", &groups);
    io.insert(".anvil/checks.just", "customized checks\n");

    update(&new, &UpdateOptions::default(), &mut io).unwrap();
    io.files.remove(".anvil/checks.just");
    let released = update(&new, &UpdateOptions::default(), &mut io).unwrap();

    let checks = io
        .files
        .iter()
        .find_map(|(path, body)| path.eq_ignore_ascii_case(".anvil/checks.just").then_some(body))
        .unwrap_or_else(|| {
            panic!(
                "released update must restore checks: files={:?}, summary={}",
                io.files.keys(),
                released.summary
            )
        });
    assert_eq!(checks, "checks new\n");
    let groups = io
        .files
        .iter()
        .find_map(|(path, body)| path.eq_ignore_ascii_case(".anvil/groups.just").then_some(body))
        .expect("released update must preserve the case-only renamed groups recipe");
    assert_eq!(groups, "groups new\n", "{:?}", io.files);
}

#[test]
fn zz_case_rename_before_first_hold_preserves_exact_acceptance_without_rerun() {
    let recipe_catalog = |version: &str, suffix: &str| {
        Catalog::builder(CliMeta::new("anvil"))
            .version(version)
            .with_artifact(Artifact::owned_file(".anvil/checks.just", format!("checks {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/groups.just", format!("groups {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/helpers.just", format!("helpers {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/setup.just", format!("setup {suffix}\n")))
            .build()
            .unwrap()
    };
    let old = recipe_catalog("1.0.0", "old");
    let proposed = recipe_catalog("2.0.0", "proposed");
    let next = recipe_catalog("3.0.0", "next");
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    let groups = io.files.remove(".anvil/groups.just").unwrap();
    io.insert(".anvil/Groups.just", &groups);
    io.insert(".anvil/checks.just", "customized checks\n");

    update(&proposed, &UpdateOptions::default(), &mut io).unwrap();
    accept_all_proposals(&mut io);

    update(&next, &UpdateOptions::default(), &mut io).unwrap();

    for path in ["checks.just", "groups.just", "helpers.just", "setup.just"] {
        let body = io
            .files
            .iter()
            .find_map(|(actual, body)| actual.eq_ignore_ascii_case(&format!(".anvil/{path}")).then_some(body))
            .unwrap();
        assert!(body.contains("next"), "{path}: {body}");
        assert!(
            !io.files
                .keys()
                .any(|actual| actual.eq_ignore_ascii_case(&format!(".anvil/{path}.anvil-proposed")))
        );
    }
}

#[test]
fn zz_case_renamed_recipe_keeps_fresh_state_across_consecutive_held_upgrades() {
    let recipe_catalog = |version: &str, suffix: &str| {
        Catalog::builder(CliMeta::new("anvil"))
            .version(version)
            .with_artifact(Artifact::owned_file(".anvil/checks.just", format!("checks {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/groups.just", format!("groups {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/helpers.just", format!("helpers {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/setup.just", format!("setup {suffix}\n")))
            .build()
            .unwrap()
    };
    let catalogs = [
        recipe_catalog("1.0.0", "one"),
        recipe_catalog("2.0.0", "two"),
        recipe_catalog("3.0.0", "three"),
        recipe_catalog("4.0.0", "four"),
    ];
    let mut io = repository();
    update(&catalogs[0], &UpdateOptions::default(), &mut io).unwrap();
    let groups = io.files.remove(".anvil/groups.just").unwrap();
    io.insert(".anvil/Groups.just", &groups);
    io.insert(".anvil/checks.just", "customized checks one\n");

    update(&catalogs[1], &UpdateOptions::default(), &mut io).unwrap();
    accept_all_proposals(&mut io);
    io.insert(".anvil/checks.just", "customized checks two\n");
    update(&catalogs[2], &UpdateOptions::default(), &mut io).unwrap();
    accept_all_proposals(&mut io);

    update(&catalogs[3], &UpdateOptions::default(), &mut io).unwrap();

    for path in ["checks.just", "groups.just", "helpers.just", "setup.just"] {
        let body = io
            .files
            .iter()
            .find_map(|(actual, body)| actual.eq_ignore_ascii_case(&format!(".anvil/{path}")).then_some(body))
            .unwrap();
        assert!(body.contains("four"), "{path}: {body}");
        assert!(
            !io.files
                .keys()
                .any(|actual| actual.eq_ignore_ascii_case(&format!(".anvil/{path}.anvil-proposed")))
        );
    }
}

#[test]
fn zz_case_renamed_normal_write_discards_stale_deferred_state() {
    let recipe_catalog = |version: &str, suffix: &str| {
        Catalog::builder(CliMeta::new("anvil"))
            .version(version)
            .with_artifact(Artifact::owned_file(".anvil/checks.just", format!("checks {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/groups.just", format!("groups {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/helpers.just", format!("helpers {suffix}\n")))
            .with_artifact(Artifact::owned_file(".anvil/setup.just", format!("setup {suffix}\n")))
            .build()
            .unwrap()
    };
    let old = recipe_catalog("1.0.0", "old");
    let held = recipe_catalog("2.0.0", "held");
    let released = recipe_catalog("3.0.0", "released");
    let mut io = repository();
    update(&old, &UpdateOptions::default(), &mut io).unwrap();
    let groups = io.files.remove(".anvil/groups.just").unwrap();
    io.insert(".anvil/Groups.just", &groups);
    io.insert(".anvil/checks.just", "customized checks\n");
    update(&held, &UpdateOptions::default(), &mut io).unwrap();
    io.files.remove(".anvil/checks.just");

    update(&released, &UpdateOptions::default(), &mut io).unwrap();
    let settled = update(&released, &UpdateOptions::default(), &mut io).unwrap();

    assert!(settled.in_sync, "{}", settled.summary);
    assert!(!io.files[".anvil/manifest.toml"].contains("[[deferred_file]]"));
}

#[test]
fn zz_leave_alone_case_only_rename_keeps_tracking_without_reproposing() {
    let catalog = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks\n"))
        .build()
        .unwrap();
    let mut io = repository();
    update(&catalog, &UpdateOptions::default(), &mut io).unwrap();
    io.files.remove(".anvil/checks.just");
    io.insert(".anvil/Checks.just", "customized checks\n");

    update(&catalog, &UpdateOptions::default(), &mut io).unwrap();
    let repeat = update(&catalog, &UpdateOptions::default(), &mut io).unwrap();

    assert!(repeat.in_sync, "{}", repeat.summary);
    assert_eq!(io.files[".anvil/Checks.just"], "customized checks\n");
    assert!(!io.files.contains_key(".anvil/Checks.just.anvil-proposed"));
}

#[test]
fn dry_run_has_identical_planning_without_mutations() {
    for mut io in [repository(), historical()] {
        let before = io.files.clone();
        let mut options = UpdateOptions::default();
        options.dry_run = true;
        let dry = update(&upgraded_catalog(), &options, &mut io).unwrap();
        assert!(!dry.applied);
        assert!(dry.has_changes);
        assert!(!dry.in_sync);
        assert_eq!(io.files, before);
        assert!(io.mutations.is_empty(), "unexpected mutations: {:?}", io.mutations);
        options.dry_run = false;
        let applied = update(&upgraded_catalog(), &options, &mut io).unwrap();
        assert_eq!(dry.summary, applied.summary);
    }
}

#[test]
fn dry_run_reports_identical_legacy_manifest_retirement() {
    let mut io = repository();
    update(&upgraded_catalog(), &UpdateOptions::default(), &mut io).unwrap();
    let current = io.files[".anvil/manifest.toml"].clone();
    io.insert(".anvil.lock", &current);
    io.mutations.clear();

    let before = io.files.clone();
    let mut options = UpdateOptions::default();
    options.dry_run = true;
    let dry = update(&upgraded_catalog(), &options, &mut io).unwrap();
    assert!(dry.has_changes, "legacy manifest retirement must be planned");
    assert!(!dry.in_sync);
    assert_eq!(io.files, before);
    assert!(io.mutations.is_empty(), "unexpected mutations: {:?}", io.mutations);

    options.dry_run = false;
    let applied = update(&upgraded_catalog(), &options, &mut io).unwrap();
    assert_eq!(dry.summary, applied.summary);
    assert!(!io.files.contains_key(".anvil.lock"));
    assert!(update(&upgraded_catalog(), &UpdateOptions::default(), &mut io).unwrap().in_sync);
}

#[test]
fn dry_run_reports_refusals_without_publishing_even_safe_changes() {
    let mut io = historical();
    io.insert(".gitattributes", &HISTORICAL_HOST.replace("*.sh text eol=lf", "*.sh -text"));
    let before = io.files.clone();
    let mut options = UpdateOptions::default();
    options.dry_run = true;
    let result = update(&upgraded_catalog(), &options, &mut io).unwrap();
    assert!(!result.in_sync);
    assert!(!result.refusals.is_empty(), "{}", result.summary);
    assert!(!result.applied);
    assert_eq!(io.files, before);
    assert!(io.mutations.is_empty(), "unexpected mutations: {:?}", io.mutations);
}

#[test]
fn lock_only_version_update_is_detected_and_then_idempotent() {
    let mut io = repository();
    let initial = upgraded_catalog();
    update(&initial, &UpdateOptions::default(), &mut io).unwrap();
    let changed = initial.into_builder().version("1.1.0").build().unwrap();
    let artifacts = io.files.clone();
    let result = update(&changed, &UpdateOptions::default(), &mut io).unwrap();
    assert!(result.has_changes);
    assert!(io.files[".anvil/manifest.toml"].contains("tool_version = \"1.1.0\""));
    assert_eq!(io.files["owned.just"], artifacts["owned.just"]);
    assert_eq!(io.files[".gitattributes"], artifacts[".gitattributes"]);
    assert!(update(&changed, &UpdateOptions::default(), &mut io).unwrap().in_sync);
}

#[cfg_attr(
    miri,
    ignore = "full-catalog generation and hashing are expensive to interpret; safe orchestration is covered by native tests and smaller Miri engine cases"
)]
#[test]
fn full_catalog_workspace_discovery_and_case_resolution_use_memory() {
    let mut io = repository();
    io.insert(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\", \"crates/alpha\", \"extras/*\"]\n",
    );
    io.insert("crates/alpha/Cargo.toml", "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\n");
    io.insert("crates/not-a-crate/notes.txt", "not a member");
    io.insert("crates/manifest-directory/Cargo.toml/notes.txt", "not a manifest");
    io.insert("crates/README.txt", "not a directory");
    io.insert("extras", "not a directory either");
    io.insert("justfile", "host:\n    @echo host\n");
    let result = update(&Catalog::anvil(), &UpdateOptions::default(), &mut io).unwrap();
    assert!(result.refusals.is_empty(), "{}", result.summary);
    assert!(io.files["justfile"].starts_with("host:\n    @echo host\n"));
    assert!(!io.files.contains_key("Justfile"));
    assert!(io.files["crates/alpha/Cargo.toml"].contains("workspace = true"));
    assert_eq!(io.files["crates/manifest-directory/Cargo.toml/notes.txt"], "not a manifest");
    assert!(update(&Catalog::anvil(), &UpdateOptions::default(), &mut io).unwrap().in_sync);
}

#[cfg_attr(
    miri,
    ignore = "full-catalog generation and hashing are expensive to interpret; safe orchestration is covered by native tests and smaller Miri engine cases"
)]
#[test]
fn upgrading_from_cargo_spellcheck_applies_the_spellotron_migration() {
    // Local-backend output of the published cargo-anvil 0.30.0, trimmed to the files this
    // migration touches; the manifest still records every other artifact, which is recreated.
    const OLD_RECIPE: &str = "cargo spellcheck-helper prepare-dictionary";
    let mut io = MemoryRepository::default();
    io.insert("Cargo.toml", include_str!("fixtures/update-0.30.0/Cargo.toml.in"));
    io.insert("crates/alpha/Cargo.toml", "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\n");
    io.insert("Justfile", include_str!("fixtures/update-0.30.0/Justfile"));
    io.insert("spellcheck.toml", include_str!("fixtures/update-0.30.0/spellcheck.toml"));
    io.insert(".anvil/anvil.just", include_str!("fixtures/update-0.30.0/anvil.just"));
    io.insert(".anvil/checks.just", include_str!("fixtures/update-0.30.0/checks.just"));
    io.insert(".anvil/manifest.toml", include_str!("fixtures/update-0.30.0/manifest.toml"));
    assert!(io.files[".anvil/checks.just"].contains(OLD_RECIPE));
    let edited = io.files["spellcheck.toml"].replace("allow_concatenation = true", "allow_concatenation = false");
    io.insert("spellcheck.toml", &edited);

    let result = update(&Catalog::anvil(), &UpdateOptions::default(), &mut io).unwrap();

    assert_eq!(result.refusals.len(), 1, "{}", result.summary);
    assert!(result.refusals[0].contains("anvil-spellcheck-quirks"), "{}", result.summary);
    assert!(result.summary.contains("then delete spellcheck.toml"), "{}", result.summary);
    let spellcheck = &io.files["spellcheck.toml"];
    assert!(
        !spellcheck.contains("anvil-spellcheck-root") && !spellcheck.contains("anvil-spellcheck-hunspell"),
        "{spellcheck}"
    );
    assert!(spellcheck.contains("allow_concatenation = false"), "{spellcheck}");
    let manifest = &io.files[".anvil/manifest.toml"];
    assert!(
        !manifest.contains("anvil-spellcheck-root") && !manifest.contains("anvil-spellcheck-hunspell"),
        "{manifest}"
    );
    assert!(manifest.contains("anvil-spellcheck-quirks"), "{manifest}");
    assert!(manifest.contains("anvil-workspace-spellotron"), "{manifest}");
    let cargo = &io.files["Cargo.toml"];
    assert!(cargo.contains("[workspace.metadata.spellotron.vocabulary]"), "{cargo}");
    let justfile = &io.files["Justfile"];
    assert!(justfile.starts_with("default:\n    @just --list\n"), "{justfile}");
    assert!(justfile.contains("import '.anvil/anvil.just'"), "{justfile}");
    assert!(io.files[".anvil/anvil.just"].contains("import 'checks.just'"));
    let checks = &io.files[".anvil/checks.just"];
    assert!(
        checks.contains("\nanvil-spellcheck:") && checks.contains("cargo spellotron"),
        "{checks}"
    );
    assert!(!checks.contains(OLD_RECIPE), "{checks}");
    assert!(manifest.contains(".anvil/checks.just"), "{manifest}");
}

#[cfg_attr(
    miri,
    ignore = "full-catalog generation and hashing are expensive to interpret; safe orchestration is covered by native tests and smaller Miri engine cases"
)]
#[test]
fn equivalent_workspace_paths_resolve_to_the_same_memory_files() {
    for member in ["crates/alpha", "./crates/alpha", "crates/*", "./crates/*"] {
        let mut io = repository();
        io.insert("./Cargo.toml", &format!("[workspace]\nmembers = [\"{member}\"]\n"));
        io.insert("./crates/alpha/./Cargo.toml", "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\n");
        let result = update(&Catalog::anvil(), &UpdateOptions::default(), &mut io).unwrap();
        assert!(result.refusals.is_empty(), "{}", result.summary);
        assert!(io.files["crates/alpha/Cargo.toml"].contains("workspace = true"));
        assert!(update(&Catalog::anvil(), &UpdateOptions::default(), &mut io).unwrap().in_sync);
    }
}

#[test]
fn ownership_guard_precedes_workspace_reads_and_force_switches_owner() {
    let mut io = historical();
    io.insert(
        ".anvil/manifest.toml",
        &HISTORICAL_LOCK.replace("tool = \"anvil\"", "tool = \"another\""),
    );
    io.insert("Cargo.toml", "invalid TOML");
    let error = update(&upgraded_catalog(), &UpdateOptions::default(), &mut io).unwrap_err();
    assert!(error.to_string().contains("managed by 'another'"));
    assert!(io.mutations.is_empty(), "unexpected mutations: {:?}", io.mutations);
    io.insert("Cargo.toml", CARGO);
    let mut options = UpdateOptions::default();
    options.force = true;
    update(&upgraded_catalog(), &options, &mut io).unwrap();
    assert!(io.files[".anvil/manifest.toml"].contains("tool = \"anvil\""));
}

#[test]
fn disabling_a_backend_removes_only_unchanged_owned_files() {
    let mut io = repository();
    let mut options = UpdateOptions::default();
    options.backends = vec![Backend::GitHub, Backend::Ado];
    update(&upgraded_catalog(), &options, &mut io).unwrap();
    io.insert(".azuredevops/test.yml", "customized pipeline\n");
    options.backends.clear();
    update(&upgraded_catalog(), &options, &mut io).unwrap();
    assert!(!io.files.contains_key(".github/workflows/test.yml"));
    assert_eq!(io.files[".azuredevops/test.yml"], "customized pipeline\n");
    assert!(!io.files[".anvil/manifest.toml"].contains(".azuredevops/test.yml"));
    assert!(
        io.mutations
            .iter()
            .any(|operation| operation == "remove .github/workflows/test.yml")
    );
}

#[derive(Default)]
struct FailingIo {
    repository: MemoryRepository,
    read_alias: Option<(std::path::PathBuf, std::path::PathBuf)>,
    read: Option<String>,
    read_skip: Cell<usize>,
    directory: Option<String>,
    directory_skip: Cell<usize>,
    directory_matches: Cell<usize>,
    write: Option<String>,
    remove: Option<String>,
    fail_second_lock_read: bool,
    lock_reads: Cell<usize>,
    manifests: Option<Vec<std::path::PathBuf>>,
    fail_inventory: bool,
}

impl UpdateIo for FailingIo {
    fn cargo_manifests(&self) -> Result<Vec<std::path::PathBuf>, AppError> {
        if self.fail_inventory {
            return Err(app_err!("scripted inventory failure"));
        }
        Ok(self.manifests.clone().unwrap_or_else(|| vec!["Cargo.toml".into()]))
    }

    fn read_file(&self, path: &Path) -> Result<Option<String>, AppError> {
        if path == Path::new(".anvil/manifest.toml") {
            self.lock_reads.set(self.lock_reads.get() + 1);
            if self.fail_second_lock_read && self.lock_reads.get() == 2 {
                return Err(app_err!("late lock read failed"));
            }
        }
        if self.read.as_deref().is_some_and(|fail| path == Path::new(fail)) {
            if self.read_skip.get() == 0 {
                return Err(app_err!("scripted read failure"));
            }
            self.read_skip.set(self.read_skip.get() - 1);
        }
        let path = self
            .read_alias
            .as_ref()
            .filter(|(alias, _)| alias == path)
            .map_or(path, |(_, actual)| actual.as_path());
        self.repository.read_file(path)
    }

    fn read_directory(&self, path: &Path) -> Result<Option<Vec<RepositoryEntry>>, AppError> {
        if self.directory.as_deref().is_some_and(|fail| path == Path::new(fail)) {
            self.directory_matches.set(self.directory_matches.get() + 1);
            if self.directory_skip.get() == 0 {
                return Err(app_err!("scripted directory failure"));
            }
            self.directory_skip.set(self.directory_skip.get() - 1);
        }
        self.repository.read_directory(path)
    }

    fn write_file(&mut self, path: &Path, content: &str) -> Result<(), AppError> {
        if self.write.as_deref().is_some_and(|fail| path == Path::new(fail)) {
            return Err(app_err!("scripted write failure"));
        }
        self.repository.write_file(path, content)
    }

    fn remove_file(&mut self, path: &Path) -> std::io::Result<()> {
        if self.remove.as_deref().is_some_and(|fail| path == Path::new(fail)) {
            return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "scripted delete failure"));
        }
        self.repository.remove_file(path)
    }
}

#[test]
fn promotion_errors_stop_before_planning() {
    let old = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks old\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups old\n"))
        .build()
        .unwrap();
    let new = Catalog::builder(CliMeta::new("anvil"))
        .version("2.0.0")
        .with_artifact(Artifact::owned_file(".anvil/checks.just", "checks new\n"))
        .with_artifact(Artifact::owned_file(".anvil/groups.just", "groups new\n"))
        .build()
        .unwrap();
    let mut repository = repository();
    update(&old, &UpdateOptions::default(), &mut repository).unwrap();
    repository.insert(".anvil/checks.just", "customized checks\n");
    update(&new, &UpdateOptions::default(), &mut repository).unwrap();
    repository.mutations.clear();

    for (read, directory, expected) in [
        (Some(".anvil/checks.just"), None, "scripted read failure"),
        (None, Some(""), "scripted directory failure"),
    ] {
        let mut io = FailingIo {
            repository: repository.clone(),
            read: read.map(str::to_owned),
            directory: directory.map(str::to_owned),
            ..FailingIo::default()
        };
        let error = update(&new, &UpdateOptions::default(), &mut io).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
        assert_eq!(io.repository.mutations.len(), 0);
    }
}

#[test]
fn nested_discovery_read_failures_are_returned_without_mutations() {
    for (read, skip) in [
        (Some("rust/Cargo.toml"), 0),
        (Some("rust/app/Cargo.toml"), 0),
        (Some("rust/app/Cargo.toml"), 1),
        (Some("rust/util/Cargo.toml"), 0),
        (Some("rust/util/Cargo.toml"), 1),
        (Some("rust/.anvil/manifest.toml"), 0),
        (Some("rust/.anvil.lock"), 0),
        (None, 0),
    ] {
        let mut io = FailingIo {
            read: read.map(str::to_owned),
            read_skip: Cell::new(skip),
            manifests: Some(vec!["rust/Cargo.toml".into()]),
            fail_inventory: read.is_none(),
            ..FailingIo::default()
        };
        io.repository.insert("rust/Cargo.toml", "[workspace]\nmembers = [\"app\"]\n");
        io.repository.insert(
            "rust/app/Cargo.toml",
            &format!("{CARGO}\n[dependencies]\nutil = {{ path = \"../util\" }}\n"),
        );
        io.repository.insert("rust/util/Cargo.toml", CARGO);
        let before = io.repository.files.clone();
        let error = update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap_err();
        assert_eq!(
            error.to_string(),
            if read.is_some() {
                "scripted read failure"
            } else {
                "scripted inventory failure"
            }
        );
        assert_eq!(io.repository.files, before);
        assert_eq!(io.repository.mutations, Vec::<String>::new());
    }
}

#[test]
fn nested_predecessor_refusal_prefers_the_current_manifest_when_both_exist() {
    let mut io = FailingIo {
        manifests: Some(vec!["rust/Cargo.toml".into()]),
        ..FailingIo::default()
    };
    io.repository.insert("rust/Cargo.toml", CARGO);
    io.repository.insert("rust/.anvil/manifest.toml", "current ownership");
    io.repository.insert("rust/.anvil.lock", "legacy ownership");
    let error = update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap_err();
    assert!(
        error
            .to_string()
            .replace('\\', "/")
            .starts_with("existing workspace-local Anvil ownership at rust/.anvil/manifest.toml;"),
        "{error}"
    );
    assert_eq!(io.repository.mutations, Vec::<String>::new());
}

#[test]
fn inventory_case_alias_is_recognized_as_an_existing_workspace_member() {
    let mut io = FailingIo {
        manifests: Some(vec!["rust/Cargo.toml".into(), "RUST/app/Cargo.toml".into()]),
        read_alias: Some(("RUST/app/Cargo.toml".into(), "rust/app/Cargo.toml".into())),
        ..FailingIo::default()
    };
    io.repository.insert("rust/Cargo.toml", "[workspace]\nmembers = ['app']\n");
    io.repository.insert("rust/app/Cargo.toml", CARGO);
    let result = update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap();
    assert!(result.refusals.is_empty(), "{}", result.summary);
    assert!(io.repository.files["rust/app/Cargo.toml"].contains("[lints]\nworkspace = true"));
    assert!(!io.repository.files.contains_key("RUST/app/Cargo.toml"));
    assert!(update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap().in_sync);
}

#[test]
fn unmatched_inventory_preserves_identity_resolution_errors_without_mutation() {
    for directory in ["", "other"] {
        let mut io = FailingIo {
            manifests: Some(vec![
                "rust/Cargo.toml".into(),
                "rust/app/Cargo.toml".into(),
                "other/Cargo.toml".into(),
            ]),
            directory: Some(directory.to_owned()),
            ..FailingIo::default()
        };
        io.repository.insert("rust/Cargo.toml", "[workspace]\nmembers = ['app']\n");
        io.repository.insert("rust/app/Cargo.toml", CARGO);
        io.repository.insert("other/Cargo.toml", CARGO);
        let error = update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap_err();
        assert!(format!("{error:?}").contains("scripted directory failure"), "{error:?}");
        assert_eq!(io.repository.mutations, Vec::<String>::new());
    }
}

#[test]
fn invalid_native_manifest_inventory_is_rejected_without_mutation() {
    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt as _;
    #[cfg(windows)]
    use std::os::windows::ffi::OsStringExt as _;

    #[cfg(windows)]
    let directory = std::ffi::OsString::from_wide(&[0xD800]);
    #[cfg(unix)]
    let directory = std::ffi::OsString::from_vec(vec![0xFF]);
    let manifest = std::path::PathBuf::from(directory).join("Cargo.toml");
    for (text, with_workspace) in [
        (CARGO.to_owned(), false),
        (format!("{CARGO}\n[workspace]\n"), false),
        (CARGO.to_owned(), true),
    ] {
        let mut io = FailingIo {
            manifests: Some(if with_workspace {
                vec!["rust/Cargo.toml".into(), manifest.clone()]
            } else {
                vec![manifest.clone()]
            }),
            ..FailingIo::default()
        };
        io.repository.insert(&manifest.to_string_lossy(), &text);
        if with_workspace {
            io.repository.insert("rust/Cargo.toml", &format!("{CARGO}\n[workspace]\n"));
        }
        let before = io.repository.files.clone();
        let error = update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap_err();
        assert!(error.to_string().contains("repository path is not UTF-8"), "{error:?}");
        assert_eq!(io.repository.files, before);
        assert_eq!(io.repository.mutations, Vec::<String>::new());
    }
}

#[test]
fn manifest_inventory_is_deduplicated_and_deleted_entries_do_not_stop_discovery() {
    let mut io = FailingIo {
        manifests: Some(vec![
            "z/Cargo.toml".into(),
            "deleted/Cargo.toml".into(),
            "a/Cargo.toml".into(),
            "z/Cargo.toml".into(),
            "metadata/Cargo.toml".into(),
        ]),
        ..FailingIo::default()
    };
    io.repository.insert("z/Cargo.toml", CARGO);
    io.repository.insert("a/Cargo.toml", CARGO);
    io.repository.insert("metadata/Cargo.toml", "[lints.rust]\nunsafe_code = 'deny'\n");
    let error = update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap_err();
    assert_eq!(
        error.to_string().replace('\\', "/"),
        "multiple Cargo workspaces found; refusing to choose between: a/Cargo.toml, z/Cargo.toml"
    );
    io.repository.files.remove("z/Cargo.toml");
    let result = update(&workspace_catalog(), &UpdateOptions::default(), &mut io).unwrap();
    assert!(result.refusals.is_empty(), "{}", result.summary);
    assert!(!io.repository.files.contains_key("Cargo.toml"));
    assert_eq!(io.repository.files["metadata/Cargo.toml"], "[lints.rust]\nunsafe_code = 'deny'\n");
}

#[test]
fn root_only_io_defaults_do_not_discover_nested_packages() {
    struct RootOnlyIo(MemoryRepository);

    impl UpdateIo for RootOnlyIo {
        fn read_file(&self, path: &Path) -> Result<Option<String>, AppError> {
            self.0.read_file(path)
        }

        fn read_directory(&self, path: &Path) -> Result<Option<Vec<RepositoryEntry>>, AppError> {
            self.0.read_directory(path)
        }

        fn write_file(&mut self, path: &Path, content: &str) -> Result<(), AppError> {
            self.0.write_file(path, content)
        }

        fn remove_file(&mut self, path: &Path) -> std::io::Result<()> {
            self.0.remove_file(path)
        }
    }

    let mut io = RootOnlyIo(MemoryRepository::default());
    io.0.insert("rust/Cargo.toml", CARGO);
    let before = io.0.files.clone();
    let error = update(&catalog(""), &UpdateOptions::default(), &mut io).unwrap_err();
    assert_eq!(
        error.to_string(),
        "no Cargo.toml at the repository root or in the repository's Cargo manifest inventory"
    );
    assert_eq!(io.0.files, before);
    assert_eq!(io.0.mutations, Vec::<String>::new());
    io.0.insert("Cargo.toml", CARGO);
    let result = update(&catalog(""), &UpdateOptions::default(), &mut io).unwrap();
    assert!(result.refusals.is_empty(), "{}", result.summary);
    assert_eq!(io.0.files["rust/Cargo.toml"], CARGO);
    assert_eq!(io.0.files["owned.just"], "new recipe\n");
}

#[test]
fn read_directory_and_late_lock_failures_stop_before_publication() {
    for (read, directory, late, expected) in [
        (Some("Cargo.toml"), None, false, "scripted read failure"),
        (Some(".anvil/manifest.toml"), None, false, "scripted read failure"),
        (Some(".gitattributes"), None, false, "scripted read failure"),
        (Some("owned.just"), None, false, "scripted read failure"),
        (None, Some(""), false, "scripted directory failure"),
        (None, None, true, "late lock read failed"),
    ] {
        let mut io = FailingIo {
            repository: historical(),
            read: read.map(str::to_owned),
            directory: directory.map(str::to_owned),
            fail_second_lock_read: late,
            ..FailingIo::default()
        };
        let before = io.repository.files.clone();
        let error = update(&upgraded_catalog(), &UpdateOptions::default(), &mut io).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
        if late {
            assert_eq!(io.lock_reads.get(), 2);
        }
        assert_eq!(io.repository.files, before);
        assert!(
            io.repository.mutations.is_empty(),
            "unexpected mutations: {:?}",
            io.repository.mutations
        );
    }

    let old = Catalog::builder(CliMeta::new("anvil"))
        .version("1.0.0")
        .with_artifact(Artifact::owned_file("Jobs/ci.just", "old\n"))
        .build()
        .unwrap();
    let new = Catalog::builder(CliMeta::new("anvil"))
        .version("2.0.0")
        .with_artifact(Artifact::owned_file("jobs/ci.just", "new\n"))
        .build()
        .unwrap();
    let setup = || {
        let mut repository = repository();
        update(&old, &UpdateOptions::default(), &mut repository).unwrap();
        repository.files.remove("Jobs/ci.just");
        repository.insert("Jobs/keep.txt", "");
        repository.insert("jobs/keep.txt", "");
        repository.mutations.clear();
        repository
    };
    let mut probe = FailingIo {
        repository: setup(),
        directory: Some("Jobs".to_owned()),
        directory_skip: Cell::new(usize::MAX),
        ..FailingIo::default()
    };
    update(&new, &UpdateOptions::default(), &mut probe).unwrap();
    let exact_read = probe.directory_matches.get();
    assert!(exact_read > 0, "expected an exact-entry directory read");

    let mut io = FailingIo {
        repository: setup(),
        directory: Some("Jobs".to_owned()),
        directory_skip: Cell::new(exact_read - 1),
        ..FailingIo::default()
    };

    let error = update(&new, &UpdateOptions::default(), &mut io).unwrap_err();

    assert_eq!(error.to_string(), "scripted directory failure");
    assert_eq!(io.repository.mutations.len(), 0);
}

#[test]
fn initial_manifest_read_failure_is_returned_without_mutation() {
    for path in [".anvil/manifest.toml", ".anvil.lock"] {
        let mut io = FailingIo {
            repository: historical(),
            read: Some(path.to_owned()),
            ..FailingIo::default()
        };
        let before = io.repository.files.clone();
        let error = update(&upgraded_catalog(), &UpdateOptions::default(), &mut io).unwrap_err();
        assert_eq!(error.message(), "scripted read failure");
        assert_eq!(io.repository.files, before);
        assert_eq!(io.repository.mutations, Vec::<String>::new());
    }
}

#[test]
fn failed_artifact_or_lock_writes_do_not_publish_a_successful_lock() {
    for path in [".gitattributes", "owned.just", ".anvil/manifest.toml"] {
        let mut io = FailingIo {
            repository: historical(),
            write: Some(path.to_owned()),
            ..FailingIo::default()
        };
        let error = update(&upgraded_catalog(), &UpdateOptions::default(), &mut io).unwrap_err();
        assert!(error.to_string().contains("scripted write failure"));
        assert_eq!(io.repository.files[".anvil/manifest.toml"], HISTORICAL_LOCK);
    }
}

#[test]
fn removal_failure_prevents_lock_publication() {
    let mut io = FailingIo {
        repository: repository(),
        ..FailingIo::default()
    };
    let mut options = UpdateOptions::default();
    options.backends = vec![Backend::GitHub];
    update(&upgraded_catalog(), &options, &mut io).unwrap();
    let lock = io.repository.files[".anvil/manifest.toml"].clone();
    io.remove = Some(".github/workflows/test.yml".to_owned());
    options.backends.clear();
    let error = update(&upgraded_catalog(), &options, &mut io).unwrap_err();
    assert!(error.to_string().contains("scripted delete failure"));
    assert_eq!(io.repository.files[".anvil/manifest.toml"], lock);
}

#[test]
fn legacy_manifest_removal_failure_retains_context() {
    let mut io = FailingIo {
        repository: historical(),
        remove: Some(".anvil.lock".to_owned()),
        ..FailingIo::default()
    };
    io.repository.insert(".anvil.lock", HISTORICAL_LOCK);
    let error = update(&upgraded_catalog(), &UpdateOptions::default(), &mut io).unwrap_err();
    assert!(error.to_string().contains("failed to retire legacy manifest"), "{error}");
    assert_eq!(
        error.find_source::<std::io::Error>().map(std::io::Error::kind),
        Some(std::io::ErrorKind::PermissionDenied)
    );
}

#[test]
fn proposal_failure_preserves_the_original_and_previous_lock() {
    let mut io = FailingIo {
        repository: historical(),
        write: Some("owned.just.anvil-proposed".to_owned()),
        ..FailingIo::default()
    };
    io.repository.insert("owned.just", "host recipe\n");
    let error = update(&upgraded_catalog(), &UpdateOptions::default(), &mut io).unwrap_err();
    assert!(error.to_string().contains("scripted write failure"));
    assert_eq!(io.repository.files["owned.just"], "host recipe\n");
    assert!(!io.repository.files.contains_key("owned.just.anvil-proposed"));
    assert_eq!(io.repository.files[".anvil/manifest.toml"], HISTORICAL_LOCK);
}

#[test]
fn missing_root_manifest_returns_an_error_without_mutation() {
    let mut io = MemoryRepository::default();
    let error = update(&upgraded_catalog(), &UpdateOptions::default(), &mut io).unwrap_err();
    assert!(error.to_string().contains("no Cargo.toml at the repository root"), "{error}");
    assert!(io.files.is_empty(), "unexpected files: {:?}", io.files);
    assert!(io.mutations.is_empty(), "unexpected mutations: {:?}", io.mutations);
}

#[test]
fn workspace_member_read_and_enumeration_failures_do_not_mutate() {
    for (member, read, directory, expected) in [
        ("crates/*", Some("crates/alpha/Cargo.toml"), None, "scripted read failure"),
        ("crates/alpha", Some("crates/alpha/Cargo.toml"), None, "scripted read failure"),
        ("crates/*", None, Some("crates"), "scripted directory failure"),
        ("crates/*", None, Some("crates/alpha/Cargo.toml"), "scripted directory failure"),
    ] {
        let mut io = FailingIo {
            repository: repository(),
            read: read.map(str::to_owned),
            directory: directory.map(str::to_owned),
            ..FailingIo::default()
        };
        io.repository
            .insert("Cargo.toml", &format!("[workspace]\nmembers = [\"{member}\"]\n"));
        io.repository
            .insert("crates/alpha/Cargo.toml", "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\n");
        let before = io.repository.files.clone();
        let error = update(&upgraded_catalog(), &UpdateOptions::default(), &mut io).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
        assert_eq!(io.repository.files, before);
        assert!(
            io.repository.mutations.is_empty(),
            "unexpected mutations: {:?}",
            io.repository.mutations
        );
    }
}

#[test]
fn artifact_reads_reject_directories_and_file_parents_before_mutation() {
    for (artifact, obstruction, expected) in [
        ("owned.just", "owned.just/notes.txt", "is a directory"),
        ("nested/owned.just", "nested", "parent 'nested' is a file"),
    ] {
        let mut io = repository();
        io.insert(obstruction, "repository content\n");
        let before = io.files.clone();
        let catalog = Catalog::builder(CliMeta::new("anvil"))
            .with_artifact(Artifact::owned_file(artifact, "generated\n"))
            .build()
            .unwrap();
        let error = update(&catalog, &UpdateOptions::default(), &mut io).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
        assert!(error.to_string().contains(artifact), "{error}");
        assert_eq!(io.files, before);
        assert!(io.mutations.is_empty(), "unexpected mutations: {:?}", io.mutations);
    }
}

#[test]
fn artifact_writes_reject_file_directory_collisions_before_lock_publication() {
    for (first, second, expected) in [
        ("generated", "generated/owned.just", "parent 'generated' is a file"),
        ("generated/owned.just", "generated", "is a directory"),
    ] {
        let mut io = repository();
        let catalog = Catalog::builder(CliMeta::new("anvil"))
            .with_artifact(Artifact::owned_file(first, "first\n"))
            .with_artifact(Artifact::owned_file(second, "second\n"))
            .build()
            .unwrap();
        let error = update(&catalog, &UpdateOptions::default(), &mut io).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
        assert_eq!(io.files[first], "first\n");
        assert!(!io.files.contains_key(second));
        assert!(!io.files.contains_key(".anvil/manifest.toml"));
        assert_eq!(io.mutations, vec![format!("write {first}")]);
    }
}

#[test]
fn invalid_manifests_and_ambiguous_casing_fail_without_mutation() {
    for (path, content, expected) in [
        ("Cargo.toml", "not TOML", "failed to parse Cargo.toml as TOML"),
        (
            "Cargo.toml",
            "[workspace]\nmembers = []\n",
            "workspace at the repository root resolved to zero members",
        ),
        (
            ".anvil/manifest.toml",
            "not valid manifest TOML",
            "failed to parse manifest at .anvil/manifest.toml",
        ),
        (
            ".anvil/manifest.toml",
            "version = 999\n",
            "manifest schema version 999 is newer than supported",
        ),
        (
            ".anvil/manifest.toml",
            "version = 2\n[[file]]\npath = \"../escape\"\nchecksum = \"old\"\n",
            "[[file]] entry '../escape' must be a relative path inside the repository",
        ),
    ] {
        let mut io = repository();
        io.insert(path, content);
        let error = update(&upgraded_catalog(), &UpdateOptions::default(), &mut io).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
        assert!(io.mutations.is_empty(), "unexpected mutations: {:?}", io.mutations);
    }
    let mut io = repository();
    io.insert("OWNED.JUST", "one");
    io.insert("Owned.just", "two");
    let error = update(&upgraded_catalog(), &UpdateOptions::default(), &mut io).unwrap_err();
    assert!(error.to_string().contains("differ only by ASCII case"));
    assert!(error.to_string().contains("in the repository root because"), "{error}");
    assert!(io.mutations.is_empty(), "unexpected mutations: {:?}", io.mutations);
}
