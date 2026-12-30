// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

use std::fmt::Write as _;

use camino::{Utf8Path, Utf8PathBuf};
use cargo_gamma_lib::internals::commands::SelectArgs;
use cargo_gamma_lib::internals::discover::acceptance::native_test_util::{checked_survey, unmatched_exclusion};
use cargo_gamma_lib::internals::discover::{Hints, Plan, TargetFile};
use cargo_gamma_lib::internals::elements::{RunInfo, ShardInfo, Thresholds, build};
use cargo_gamma_lib::internals::exec::Workspace;
use cargo_gamma_lib::internals::exec::build_test_util::{Converger, compilation_owners};
use cargo_gamma_lib::internals::merge::merge;
use cargo_gamma_lib::internals::model::{MUTANT_ID_VERSION, Outcome};
use cargo_gamma_lib::internals::ops::{Selection, collect_candidates, into_mutants};
use cargo_gamma_lib::internals::parse::SourceFile;
use cargo_gamma_lib::testing::{clean_hints, write_fixture};
use divan::{AllocProfiler, Bencher, black_box};
use serde_json::json;
use tempfile::TempDir;

#[global_allocator]
static ALLOC: AllocProfiler = AllocProfiler::system();

fn main() {
    divan::main();
}

fn workspace() -> (TempDir, Utf8PathBuf) {
    let dir = tempfile::tempdir().unwrap_or_else(|cause| panic!("cannot create the benchmark workspace: {cause}"));
    let root = Utf8PathBuf::from_path_buf(
        dir.path()
            .canonicalize()
            .unwrap_or_else(|cause| panic!("cannot resolve the workspace: {cause}")),
    )
    .unwrap_or_else(|path| panic!("the benchmark needs a UTF-8 temporary directory: {}", path.display()));
    (dir, root)
}

#[divan::bench]
fn cleanup(bencher: Bencher<'_, '_>) {
    let (_dir, root) = workspace();
    let mut yaml = String::from("version: 4\ntool: cargo-gamma 0.10.0\ncontext: {repo_sha: abc, generated_on: '2026-01-01'}\nfiles:\n");
    for n in 0..64 {
        let attr = if n % 4 == 0 { "#[gamma::value(9)]" } else { "" };
        let source = format!(
            "{attr} pub fn f(n: u8) -> u8 {{ n + 1 }}\npub fn g() -> core::result::Result<u8, u8> {{ core::result::Result::Ok(3) }}"
        );
        write_fixture(root.as_std_path(), &[(&format!("m{n}.rs"), &source)]);
        writeln!(yaml, "- path: m{n}.rs\n  killers: []\n  mutants:").expect("writing to a String cannot fail");
        for id in 0..16 {
            writeln!(yaml, "  - {{id: '{:012x}', unviable: true}}", n * 16 + id).expect("writing to a String cannot fail");
        }
    }
    write_fixture(root.as_std_path(), &[("gamma-hints.yaml", &yaml)]);
    let hints = Hints::load(&root);
    assert_eq!(hints.ordering().len(), 1024);
    let policies = [vec!["1".into()], vec!["2".into(), "3".into()]];
    let clean = || clean_hints(&hints, &root, &policies).unwrap_or_else(|cause| panic!("cleanup failed: {cause}"));
    assert_eq!(clean().ordering(), [] as [&str; 0]);
    bencher.bench_local(clean);
}

#[divan::bench]
fn ownership(bencher: Bencher<'_, '_>) {
    let (_dir, root) = workspace();
    let manifest = root.join("Cargo.toml");
    let mut library = String::from("const TEXT: &str = include_str!(\"data.txt\");\n");
    let mut deps = String::from("lib.rs data.txt");
    write_fixture(root.as_std_path(), &[("data.txt", "data")]);
    for n in 0..50 {
        writeln!(library, "mod m{n};").expect("writing to a String cannot fail");
        write!(deps, " m{n}.rs").expect("writing to a String cannot fail");
        write_fixture(root.as_std_path(), &[(&format!("m{n}.rs"), "pub fn f() -> u8 { 1 }")]);
    }
    write_fixture(root.as_std_path(), &[("lib.rs", &library)]);
    let mut stdout = String::new();
    for n in 0..20 {
        let entry = if n < 2 { "lib.rs".to_owned() } else { format!("test{n}.rs") };
        if n >= 2 {
            write_fixture(root.as_std_path(), &[(&entry, "#[test] fn smoke() {}")]);
        }
        let inputs = if n < 2 { &deps } else { &entry };
        write_fixture(root.as_std_path(), &[(&format!("unit-{n:016x}.d"), &format!("unit: {inputs}\n"))]);
        let message = json!({
            "reason": "compiler-artifact", "manifest_path": manifest, "target": {"src_path": root.join(entry)},
            "filenames": [root.join(format!("unit-{n:016x}.rlib"))]
        });
        writeln!(stdout, "{message}").expect("writing to a String cannot fail");
    }
    let analyze = compilation_owners(&stdout, &root, manifest);
    assert_eq!(analyze(), 70);
    bencher.bench_local(analyze);
}

#[divan::bench]
fn exclusions(bencher: Bencher<'_, '_>) {
    let (_dir, root) = workspace();
    for n in 0..100 {
        for file in 0..40 {
            write_fixture(root.as_std_path(), &[(&format!("vendor/pkg{n}/{file}.js"), "")]);
        }
    }
    write_fixture(root.as_std_path(), &[("scripts/tool.rs", "fn main() {}")]);
    // The missing pattern forces both versions to complete the walk regardless of directory order.
    let args = SelectArgs {
        exclude_files: vec!["scripts/**".into(), "scripts/missing*.rs".into()],
        ..SelectArgs::default()
    };
    assert_eq!(unmatched_exclusion(&root, &args), Some("scripts/missing*.rs"));
    bencher.bench_local(|| unmatched_exclusion(&root, &args));
}

fn plan(root: &Utf8Path, files: u32, functions: u32) -> Plan {
    let mut plan = checked_survey(root.to_owned()).skeleton();
    plan.files.clear();
    let selection = Selection::parse("arith.add_to_sub").expect("arith.add_to_sub is a registered mutator");
    let mut text = String::new();
    for n in 0..functions {
        writeln!(text, "pub fn f{n}(x: u32) -> u32 {{ x + 1 }}").expect("writing to a String cannot fail");
    }
    for n in 0..files {
        let path = Utf8PathBuf::from(format!("m{n}.rs"));
        write_fixture(root.as_std_path(), &[(path.as_str(), &text)]);
        let source = SourceFile::parse(path.clone(), text.clone()).expect("each generated function is valid Rust");
        for mut mutant in into_mutants(&source, "subject", collect_candidates(&source, &selection)) {
            mutant.ordinal = u32::try_from(plan.mutants.len() + 1).expect("the fixed plans have at most 5120 mutants");
            mutant.outcome = Outcome::Killed;
            plan.mutants.push(mutant);
        }
        plan.files.push(TargetFile {
            absolute: root.join(&path),
            path,
            package: "subject".into(),
            source: Some(text.clone()),
        });
    }
    assert_eq!(plan.mutants.len(), usize::try_from(files * functions).expect("5120 fits in usize"));
    plan
}

#[divan::bench(args = ["withdrawal", "sparse"])]
fn instrument(bencher: Bencher<'_, '_>, mode: &str) {
    let (_dir, root) = workspace();
    let plan = plan(&root, 100, 10);
    let work = Workspace::adopt(root.clone(), root.join("target"));
    let mut converger = Converger::default();
    let sets = [[1, 500], [2, 501]].map(|set| set.into_iter().collect());
    let mut index = 0;
    let mut round = || {
        index ^= 1;
        if mode == "sparse" {
            converger
                .instrument_active_schema(&work, &plan, &sets[index])
                .unwrap_or_else(|cause| panic!("sparse instrumentation failed: {cause}"))
        } else {
            converger
                .instrument_schema(&work, &plan, &sets[index])
                .unwrap_or_else(|cause| panic!("withdrawal failed: {cause}"))
                .1
        }
    };
    assert_ne!(round(), [] as [Utf8PathBuf; 0]);
    bencher.bench_local(round);
}

#[divan::bench]
fn weighted_merge(bencher: Bencher<'_, '_>) {
    let (_dir, root) = workspace();
    let mut plan = plan(&root, 64, 80);
    let mut shards = Vec::new();
    let mut mutants = std::mem::take(&mut plan.mutants).into_iter();
    for index in 0..16 {
        plan.mutants = mutants.by_ref().take(if index % 2 == 0 { 480 } else { 160 }).collect();
        let info = RunInfo {
            started_at: 1,
            mutant_id_version: Some(MUTANT_ID_VERSION),
            merged: false,
            population_complete: false,
            name_filtered: false,
            tests: None,
            not_built: None,
            dropped_test_packages: Vec::new(),
            merge_provenance: None,
            shard: Some(ShardInfo {
                count: 16,
                index,
                weights: [3, 1].repeat(8),
            }),
        };
        shards.push((
            format!("shard{index}"),
            build(&plan, Thresholds::default(), Some(info)).expect("each shard has 16 positive weights and a valid index"),
        ));
    }
    assert_eq!(merge(&shards, 2, None).valid, 5120);
    bencher.bench_local(|| merge(black_box(&shards), 2, None));
}
