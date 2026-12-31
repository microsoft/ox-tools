// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

use std::fmt::Write as _;

use cargo_gamma_engine::ops::collect::{collect, collect_identities};
use cargo_gamma_engine::ops::registry::Selection;
use cargo_gamma_engine::parse::SourceFile;
use cargo_gamma_engine::schema::{AssignedMutant, Ordinal, instrument_with_guards};
use divan::{AllocProfiler, Bencher, black_box};

#[global_allocator]
static ALLOC: AllocProfiler = AllocProfiler::system();

fn main() {
    divan::main();
}

fn workload(case: &str) -> (SourceFile, Selection) {
    let mixed = case == "mixed";
    let modules = if mixed {
        128
    } else {
        case.parse::<usize>().expect("all scaling cases are decimal module counts")
    };
    let mut text = String::new();
    for index in 0..modules {
        writeln!(text, "mod sample_{index} {{ {}", include_str!("analysis/workload.rs.fixture"))
            .expect("formatting into a String cannot fail");
        if mixed {
            text.push_str(
                "#[gamma::value(9)] pub fn size(n: u8) -> u8 { n + 1 }
                 #[cfg(test)] fn test_only() -> bool { false }
                 pub fn result(n: u8) -> Result<u8, u8> { Ok(n + 2) }",
            );
        }
        text.push_str("}\n");
    }
    let selection = Selection::parse(if mixed {
        "all"
    } else {
        "literal.int_to_zero,arith.add_to_sub,relational.gt_to_ge,fn_value.empty_collection"
    })
    .expect("the workload selects registered mutators");
    (
        SourceFile::parse("analysis.rs", text).expect("the workload contains complete Rust modules"),
        selection,
    )
}

#[divan::bench(args = ["32", "128", "512", "mixed"])]
fn candidates(bencher: Bencher<'_, '_>, case: &str) {
    let (file, selection) = workload(case);
    bencher.bench_local(|| collect(black_box(&file), black_box(&selection)));
}

#[divan::bench(args = ["32", "128", "512", "mixed"])]
fn identities(bencher: Bencher<'_, '_>, case: &str) {
    let (file, selection) = workload(case);
    bencher.bench_local(|| collect_identities(black_box(&file), black_box(&selection)));
}

#[divan::bench(args = ["32", "128", "512", "mixed"])]
fn guards(bencher: Bencher<'_, '_>, case: &str) {
    let (file, selection) = workload(case);
    let candidates = collect(&file, &selection);
    let assigned = candidates
        .iter()
        .enumerate()
        .map(|(index, candidate)| {
            AssignedMutant::from_parts(
                Ordinal::new(u32::try_from(index + 1).expect("the fixed workload has fewer than u32::MAX mutants")),
                &candidate.span,
                &candidate.replacement,
                candidate.shape,
            )
        })
        .collect::<Vec<_>>();
    bencher.bench_local(|| {
        instrument_with_guards(black_box(file.text()), black_box(&assigned)).expect("the candidates came from this source")
    });
}
