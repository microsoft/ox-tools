// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![expect(clippy::unwrap_used, reason = "panic-on-failure idioms are appropriate in integration tests")]

use cargo_anvil::artifacts::justfile::checks::{careful, loom};
use cargo_anvil::artifacts::justfile::groups::{pr_miri, scheduled_runtime_analysis as scheduled_runtime_analysis_group};
use cargo_anvil::artifacts::justfile::helpers::checks::miri;
use cargo_anvil::artifacts::justfile::helpers::common;
use cargo_anvil::artifacts::justfile::helpers::groups::scheduled_runtime_analysis as scheduled_runtime_analysis_helper;

fn recipe_block<'a>(body: &'a str, recipe: &str) -> &'a str {
    let recipe_start = body
        .lines()
        .scan(0, |offset, line| {
            let current = *offset;
            *offset += line.len() + 1;
            Some((current, line))
        })
        .find_map(|(offset, line)| line.starts_with(recipe).then_some(offset))
        .unwrap();
    let start = body[..recipe_start].rfind("\n\n").map_or(0, |index| index + 2);
    let end = body[recipe_start..].find("\n\n").map_or(body.len(), |index| recipe_start + index);
    &body[start..end]
}

fn assert_contains_all(block: &str, expected: &[&str]) {
    for text in expected {
        assert!(block.contains(text), "missing `{text}` from:\n{block}");
    }
}

#[test]
fn scheduled_dispatch_scopes_exhaustive_flags_to_miri() {
    let group = scheduled_runtime_analysis_group().body().to_owned();
    assert!(group.contains(r#"anvil-scheduled-runtime-analysis: (_anvil-unscoped "scheduled-runtime-analysis")"#));

    let common = common().body().to_owned();
    let unscoped = recipe_block(&common, "_anvil-unscoped ");
    assert_contains_all(
        unscoped,
        &["--set rust_nightly {{ quote(rust_nightly) }}", "--set anvil_impact_override off"],
    );

    let helper = scheduled_runtime_analysis_helper().body().to_owned();
    let dispatch = recipe_block(&helper, "_anvil-scheduled-runtime-analysis:");
    assert_contains_all(
        dispatch,
        &[
            "anvil-scheduled-runtime-analysis-validate-prereqs",
            "anvil-impact",
            "_anvil-scheduled-runtime-analysis-run",
        ],
    );

    let parallel = recipe_block(&helper, "_anvil-scheduled-runtime-analysis-run:");
    assert_contains_all(parallel, &["[parallel]", "_anvil-scheduled-miri", "anvil-careful", "anvil-loom"]);

    let scheduled_miri = recipe_block(&helper, "_anvil-scheduled-miri:");
    assert_contains_all(
        scheduled_miri,
        &[
            "--set rust_nightly {{ quote(rust_nightly) }}",
            r#""_anvil-scheduled-miri-encoded-rustflags""#,
            r#""_anvil-scheduled-miri-rustflags""#,
        ],
    );

    let rustflags = recipe_block(&helper, "_anvil-scheduled-miri-rustflags:");
    assert_contains_all(
        rustflags,
        &[
            r#"[env("RUSTFLAGS", anvil_miri_exhaustive_rustflags)]"#,
            "--set rust_nightly {{ quote(rust_nightly) }}",
            "_anvil-scheduled-miri-checks",
        ],
    );
    let encoded = recipe_block(&helper, "_anvil-scheduled-miri-encoded-rustflags:");
    assert_contains_all(
        encoded,
        &[
            r#"[env("CARGO_ENCODED_RUSTFLAGS", anvil_miri_exhaustive_encoded_rustflags)]"#,
            "--set rust_nightly {{ quote(rust_nightly) }}",
            "_anvil-scheduled-miri-checks",
        ],
    );
}

#[test]
fn shared_miri_runner_forwards_flags_impact_and_toolchain() {
    let helper = miri().body().to_owned();
    assert!(helper.contains("Environment values cannot contain NUL"));

    let dispatch = recipe_block(&helper, "_anvil-miri-test ");
    assert_contains_all(
        dispatch,
        &[
            r#"[env("ANVIL_IMPACT_INPUT_DIR", anvil_impact_input_dir)]"#,
            ": anvil-impact",
            "--set rust_nightly",
            "--set anvil_impact_override {{ child_mode }}",
        ],
    );

    let encoded = recipe_block(&helper, "_anvil-miri-test-encoded ");
    assert_contains_all(
        encoded,
        &[
            "$CARGO_ENCODED_RUSTFLAGS=",
            r#"else if anvil_miri_encoded_rustflags == "" { "--cfg\u{1f}" + profile_cfg }"#,
            "--set rust_nightly",
            "--set anvil_impact_override {{ anvil_impact_mode }}",
        ],
    );
    let rustflags = recipe_block(&helper, "_anvil-miri-test-rustflags ");
    assert_contains_all(
        rustflags,
        &[
            "$RUSTFLAGS=",
            "--set rust_nightly",
            "--set anvil_impact_override {{ anvil_impact_mode }}",
        ],
    );
}

#[test]
fn exhaustive_cfg_is_isolated_from_other_checks() {
    assert!(!miri().body().contains("anvil_miri_exhaustive"));
    assert!(!pr_miri().body().contains("anvil_miri_exhaustive"));
    assert!(!careful().body().contains("anvil_miri_exhaustive"));

    let loom = loom().body().to_owned();
    assert!(!loom.contains("anvil_miri_exhaustive"));
    assert!(loom.contains(r#"target."cfg(all())".rustflags=["--cfg","loom"]"#));
}

#[test]
fn exhaustive_cfg_is_declared_to_unexpected_cfgs() {
    let lint_template = include_str!("../templates/regions/cargo-rust-lints.toml");
    assert!(lint_template.contains("'cfg(anvil_miri_exhaustive)'"));
}
