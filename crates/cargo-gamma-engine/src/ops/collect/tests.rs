// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::num::NonZeroUsize;
use core::ops::Range;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::env::{current_dir, var_os};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, id};

use compact_str::CompactString;
use syn::parse_file;

use super::*;
use crate::cfg::CfgSet;
use crate::model::{MutantId, SiteIndex, mutant_id_with_discriminator, normalize_site_text};
use crate::ops::registry::{REGISTRY, Selection};
use crate::parse::SourceFile;
use crate::schema::{AssignedMutant, Ordinal, instrument, instrument_with_guards};

fn candidates(source: &str, ops: &str) -> Vec<Candidate> {
    let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
    let selection = Selection::parse(ops).unwrap();
    let defaults = Defaults::of(&file.ast);

    collect_with(&file, &selection, &CfgSet::unconditional(), &defaults)
}

/// The same collection, with `--const-fns` on.
fn const_candidates(source: &str, ops: &str) -> Vec<Candidate> {
    let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
    let mut selection = Selection::parse(ops).unwrap();
    selection.set_const_fns(true);
    let defaults = Defaults::of(&file.ast);

    collect_with(&file, &selection, &CfgSet::unconditional(), &defaults)
}

#[test]
fn doc_heavy_attributes_preserve_the_collected_population() {
    let plain = "fn f(value: u8) -> u8 { value + 7 }";
    let documented = format!("{}{}", "/// a line of documentation\n".repeat(256), plain);
    let selection = Selection::parse("arith,expr,fn_value").unwrap();
    let cfg = CfgSet::parse("").with_test();
    let definitions = |source: &str| {
        let file = SourceFile::parse("fixture.rs", source.to_owned()).unwrap();
        let candidates = collect_with(&file, &selection, &cfg, &Defaults::of_in(&file.ast, &cfg));
        into_definitions(&file, candidates)
            .into_iter()
            .map(|definition| {
                (
                    definition.id,
                    definition.mutator,
                    definition.replacement,
                    definition.site.original.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    let expected = definitions(plain);
    assert!(!expected.is_empty(), "the fixture must produce mutant definitions: {expected:?}");
    assert_eq!(definitions(&documented), expected);
}

#[test]
fn spine_extents_preserve_mutant_ids_and_ranges_over_nested_corpus() {
    let binary = format!("fn f(a: i32) -> i32 {{ {} }}", vec!["a"; 64].join(" + "));
    let nested = format!("fn f(a: i32) -> i32 {{ {}a{} }}", "(".repeat(24), ")".repeat(24));
    let loops = format!(
        "fn f(a: i32) {{ {} }}",
        "while a > 0 { for i in 0..a { if i > 0 { continue; } } }".repeat(24)
    );
    // Fixed fingerprints retain the legacy IDs, ranges, and replacement text without an alternate collector mode.
    let expected = [
        "5249e30ab4d0704aa6818c688707002d83ff950af6e254623e91032d7bf4718b",
        "ff550bae87dd06c52a33dad9e01f900e48bd7e15e76123fe92b0379549c415aa",
        "b71b419f740a6bbd7b7c830fd16c9a7c97b32fd99fc05083b1f78b6286c9a00d",
        "6fda6fa754116149639af6c1e0d824e252f91d7675064a3cd3346736775094c6",
    ];
    for (source, expected) in [binary.as_str(), nested.as_str(), loops.as_str(), EVERY_FAMILY_FIXTURE]
        .into_iter()
        .zip(expected)
    {
        let file = SourceFile::parse("fixture.rs", source.to_owned()).unwrap();
        let selection = Selection::parse("all").unwrap();
        let optimized = into_definitions(&file, collect(&file, &selection))
            .into_iter()
            .map(|definition| (definition.id.clone(), definition.span().clone(), definition.replacement))
            .collect::<Vec<_>>();
        assert!(!optimized.is_empty(), "{source}");
        assert_eq!(
            blake3::hash(format!("{optimized:?}").as_bytes()).to_hex().as_str(),
            expected,
            "{source}"
        );
    }
}

#[test]
fn prepared_schema_syntax_preserves_exact_nested_and_identifier_heavy_output() {
    let mut body = "if flag { match value { 0 => 1, _ => 2 } } else { 3 } + 7".to_owned();
    for _ in 0..8 {
        body = format!("if flag {{ ({body}) }} else {{ match value {{ 0 => 4, _ => 5 }} }} + 9");
    }
    // These fingerprints pin the complete legacy-rendered source and guard mappings for each fixed input.
    let expected = [
        "3b301fe290e7495679368c6dd0dfbd9e1c6dbf406b67aace78ff3a0e37f303e7",
        "b49d9fa610c176771952378e5fed48965f8acff0649fc6e3bd06d75894f3e759",
        "1a419f3f9186be9000e60fb52c69c58c2040cf53c763e058601d9774f7453d99",
    ];
    for (source, expected) in [
        format!("fn f(flag: bool, value: u8) -> u8 {{ ({body}) }}"),
        "fn f(if_value: u8, match_value: u8, for_value: u8, loop_value: u8) -> u8 { if_value + match_value + for_value + loop_value }"
            .to_owned(),
        "fn f(flag: bool) -> impl Iterator<Item = u8> { if flag { return 0..7; } 0..9 }".to_owned(),
    ]
    .into_iter()
    .zip(expected)
    {
        let file = SourceFile::parse("fixture.rs", source).unwrap();
        let definitions = into_definitions(
            &file,
            collect(
                &file,
                &Selection::parse("cond.negate,arith,range,fn_value.empty_collection").unwrap(),
            ),
        );
        assert!(!definitions.is_empty());
        let assigned = definitions
            .iter()
            .enumerate()
            .map(|(index, definition)| AssignedMutant::new(Ordinal::new(u32::try_from(index + 1).unwrap()), definition))
            .collect::<Vec<_>>();
        let prepared = instrument_with_guards(file.text(), &assigned).unwrap();
        assert_eq!(blake3::hash(format!("{prepared:?}").as_bytes()).to_hex().as_str(), expected);
        syn::parse_file(&prepared.0).unwrap();
    }
}

#[test]
fn nested_local_generic_collections_preserve_proven_defaults() {
    let source = "#[derive(Default)] struct Vec<T>(T);
        fn f() -> Vec<Vec<u8>> { original() }";
    let found = candidates(source, "fn_value.empty_collection");

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].replacement, "Default::default()");
    assert_eq!(found[0].confidence, Confidence::Proven);
}

#[test]
fn incomplete_indexes_do_not_supply_local_generic_collection_defaults() {
    let source = "#[derive(Default)] struct Vec<T>(T);
        fn f() -> Vec<u8> { Vec(7) }";
    let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
    let defaults = Defaults::optimistic_of_in(&file.ast, &CfgSet::unconditional());
    let found = collect_with(
        &file,
        &Selection::parse("fn_value.empty_collection").unwrap(),
        &CfgSet::unconditional(),
        &defaults,
    );

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn incomplete_indexes_do_not_supply_local_generic_map_defaults() {
    let source = "#[derive(Default)] struct HashMap<K, V>((K, V));
        fn f() -> HashMap<u8, u8> { HashMap((7, 8)) }";
    let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
    let defaults = Defaults::optimistic_of_in(&file.ast, &CfgSet::unconditional());
    let found = collect_with(
        &file,
        &Selection::parse("fn_value.empty_collection").unwrap(),
        &CfgSet::unconditional(),
        &defaults,
    );

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn shadowed_nonzero_types_do_not_claim_standard_constructor_provenance() {
    let found = candidates("struct NonZeroU8; fn f() -> NonZeroU8 { NonZeroU8 }", "fn_value.one,fn_value.two");

    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found.iter().all(|candidate| candidate.confidence == Confidence::Optimistic));

    let standard = candidates(
        "fn f() -> core::num::NonZeroU8 { core::num::NonZeroU8::new(3).unwrap() }",
        "fn_value.one,fn_value.two",
    );
    assert_eq!(standard.len(), 2, "{standard:?}");
    assert!(standard.iter().all(|candidate| candidate.confidence == Confidence::Proven));
}

fn mutators(source: &str, ops: &str) -> Vec<&'static str> {
    candidates(source, ops).into_iter().map(|c| c.mutator).collect()
}

struct CompileFixtureDir(PathBuf);

impl CompileFixtureDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);

        let current = current_dir().expect("the test process has a current directory");
        let target = var_os("CARGO_TARGET_DIR").map_or_else(
            || current.join("target"),
            |configured| {
                let configured = PathBuf::from(configured);
                if configured.is_absolute() {
                    configured
                } else {
                    current.join(configured)
                }
            },
        );
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        let directory = target
            .join("cargo-gamma-engine-compile-fixtures")
            .join(format!("{}-{sequence}", id()));
        fs::create_dir_all(&directory).expect("the fixture output directory can be created");

        Self(directory)
    }
}

impl Drop for CompileFixtureDir {
    fn drop(&mut self) {
        let _removed = fs::remove_dir_all(&self.0);
    }
}

fn compile_fixture(directory: &Path, rustc: &std::ffi::OsStr, stem: &str, source: &str) -> Output {
    let input = directory.join(format!("{stem}.rs"));
    let output = directory.join(format!("{stem}.rmeta"));
    fs::write(&input, source).expect("the compile fixture can be written");
    let result = Command::new(rustc)
        .arg("--crate-type=lib")
        // Keep this aligned with `workspace.package.edition`; this helper invokes rustc directly
        // instead of inheriting Cargo's package settings.
        .arg("--edition=2024")
        .arg("--emit=metadata")
        .arg("-o")
        .arg(&output)
        .arg(&input)
        .output()
        .expect("rustc can be launched for a compile fixture");
    let _removed = fs::remove_file(&input);
    let _removed = fs::remove_file(&output);

    result
}

fn assert_candidates_compile(source: &str, ops: &str, expected_count: NonZeroUsize) {
    let directory = CompileFixtureDir::new();
    let rustc = var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let fixtures: Vec<_> = candidates(source, ops)
        .into_iter()
        .filter(|candidate| {
            // Direct replacement cannot validate the later schema wrapper that makes the two
            // iterator branch types agree; dedicated instrumentation tests exercise `IterBlock`.
            candidate.shape != Shape::IterBlock
        })
        .map(|candidate| {
            let replacement = match candidate.shape {
                Shape::Block => format!("{{ {} }}", candidate.replacement),
                _ => candidate.replacement.to_string(),
            };
            let mut mutated = source.to_owned();
            mutated.replace_range(candidate.span.clone(), &replacement);
            (candidate, mutated)
        })
        .collect();
    assert_eq!(
        fixtures.len(),
        expected_count.get(),
        "compile fixture selection {ops:?} changed population"
    );

    let batch = fixtures
        .iter()
        .enumerate()
        .map(|(index, (_candidate, mutated))| format!("mod candidate_{index} {{ {mutated} }}"))
        .collect::<Vec<_>>()
        .join("\n");
    let batch_result = compile_fixture(&directory.0, &rustc, "batch", &batch);
    if batch_result.status.success() {
        return;
    }

    for (index, (candidate, mutated)) in fixtures.iter().enumerate() {
        let result = compile_fixture(&directory.0, &rustc, &format!("candidate-{index}"), mutated);
        assert!(
            result.status.success(),
            "{} => {}\n{}",
            candidate.mutator,
            candidate.replacement,
            String::from_utf8_lossy(&result.stderr)
        );
    }

    panic!(
        "batched candidate fixture failed although every isolated candidate compiled:\n{}",
        String::from_utf8_lossy(&batch_result.stderr)
    );
}

#[test]
fn whole_function_and_nested_boolean_mutants_instrument_together() {
    let source = r"
mod pb {
    pub struct AzureEgressTarget {
        pub host: String,
    }
}

pub fn is_azure_egress_clear_request(input: &[pb::AzureEgressTarget]) -> bool {
    input.len() == 1 && input[0].host.trim().is_empty()
}
";
    let file = SourceFile::parse("test.rs", source.to_owned()).expect("the fixture parses");
    let definitions = into_definitions(
        &file,
        collect(
            &file,
            &Selection::parse("fn_value,logical,relational").expect("the selectors resolve"),
        ),
    );
    let assigned: Vec<_> = definitions
        .iter()
        .enumerate()
        .map(|(index, definition)| {
            AssignedMutant::new(
                Ordinal::new(u32::try_from(index + 1).expect("the fixture has few mutants")),
                definition,
            )
        })
        .collect();

    let (instrumented, guards) = instrument_with_guards(file.text(), &assigned).expect("the discovered population instruments");

    assert!(
        definitions.iter().any(|mutant| mutant.mutator.as_ref() == "fn_value.bool_false"),
        "{definitions:#?}"
    );
    assert!(
        definitions.iter().any(|mutant| mutant.site.original.contains("&&")),
        "the fixture must contain nested boolean mutants: {definitions:#?}"
    );
    assert_eq!(guards.len(), definitions.len(), "{instrumented}");

    for ordinal in 1..=u32::try_from(definitions.len()).expect("the fixture has few mutants") {
        assert_eq!(
            instrumented.matches(&format!("::gamma_rt::a({ordinal}u32)")).count(),
            1,
            "ordinal {ordinal} must have exactly one guard:\n{instrumented}"
        );
        assert!(guards.contains_key(&ordinal), "ordinal {ordinal} has no recorded guard");
    }

    let _parsed = parse_file(&instrumented).expect("the complete schema remains valid Rust");
}

fn with_errors(source: &str, errors: &[&str]) -> Vec<Candidate> {
    let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
    let mut selection = Selection::empty();

    selection.set_errors(errors.iter().map(|e| (*e).to_owned()).collect());
    collect(&file, &selection)
}

/// Two replacements offered at one site must be told apart by their identifiers.
///
/// `replacement_index` is the only thing distinguishing them: same file, same item, same
/// mutator, same site text, same occurrence. It reaches `mutant_id`, and an id is not a
/// cosmetic label — suppressions name mutants by id, and incremental execution decides what it has
/// already resolved by id. Collapsing the index makes two genuinely different mutants share
/// one identity, so a suppression aimed at either silences both and an incremental run credits a
/// verdict to a mutant that never earned it.
#[test]
fn two_replacements_at_one_site_get_distinct_identifiers() {
    let found = with_errors("fn f() -> Result<i32, MyError> { Ok(1) }", &["MyError::Io", "MyError::Eof"]);

    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(found[0].span, found[1].span, "the premise is that only the index differs");
    assert_eq!(found[0].mutator, found[1].mutator);
    assert_ne!(found[0].replacement_index, found[1].replacement_index);

    let file = SourceFile::parse("test.rs", "fn f() -> Result<i32, MyError> { Ok(1) }".to_owned()).unwrap();
    let mutants = into_definitions(&file, found);

    assert_ne!(mutants[0].id, mutants[1].id, "two mutants sharing an id cannot be suppressed apart");
}

/// Multiple replacements targeting the same source span share one `MutationSite` allocation.
#[test]
fn replacements_at_same_span_share_a_site_allocation() {
    let found = with_errors("fn f() -> Result<i32, MyError> { Ok(1) }", &["MyError::Io", "MyError::Eof"]);

    assert!(found.len() >= 2);
    assert_eq!(found[0].span, found[1].span, "premise: same span");

    let file = SourceFile::parse("test.rs", "fn f() -> Result<i32, MyError> { Ok(1) }".to_owned()).unwrap();
    let mutants = into_definitions(&file, found);

    assert!(
        std::sync::Arc::ptr_eq(&mutants[0].site, &mutants[1].site),
        "two definitions at the same span must share one MutationSite"
    );
    assert_eq!(mutants[0].site.original, mutants[1].site.original);
    assert_eq!(mutants[0].site.line, mutants[1].site.line);
}

/// The number of replacements at one site does not consume occurrence numbers belonging to later
/// identical sites.
#[test]
fn occurrence_counts_sites_instead_of_replacements() {
    let item = "fn f() -> Result<i32, MyError> { Ok(1) }";
    let source = format!("{item}\n{item}");
    let file = SourceFile::parse("test.rs", source).unwrap();
    let first = with_errors(item, &["MyError::Io", "MyError::Eof"]);
    let mut second = first.clone();

    for candidate in &mut second {
        candidate.span = candidate.span.start + item.len() + 1..candidate.span.end + item.len() + 1;
        candidate.identity_occurrence = None;
    }

    let mutants = into_definitions(&file, first.into_iter().chain(second).collect());
    let occurrences: Vec<u32> = mutants.iter().map(|mutant| mutant.occurrence).collect();

    assert_eq!(occurrences, vec![0, 0, 1, 1]);
}

#[test]
fn reserved_occurrences_are_preloaded_before_manual_fallbacks() {
    let item = "fn f() -> Result<i32, MyError> { Ok(1) }";
    let source = format!("{item}\n{item}");
    let file = SourceFile::parse("test.rs", source).unwrap();
    let reserved = with_errors(item, &["MyError::Io", "MyError::Eof"]);
    let mut manual = reserved.clone();
    for candidate in &mut manual {
        candidate.span = candidate.span.start + item.len() + 1..candidate.span.end + item.len() + 1;
        candidate.identity_occurrence = None;
    }

    let mutants = into_definitions(&file, manual.into_iter().chain(reserved).collect());
    let occurrences = mutants.iter().map(|mutant| mutant.occurrence).collect::<Vec<_>>();
    let ids = mutants.iter().map(|mutant| &mutant.id).collect::<crate::HashSet<_>>();

    assert_eq!(occurrences, vec![1, 1, 0, 0]);
    assert_eq!(ids.len(), mutants.len());
}

#[test]
fn reserved_occurrences_follow_source_order_through_nested_calls() {
    let source = "fn f(n: u8) -> u8 { u8::from(n).max(n) }";
    let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
    let found = candidates(source, "expr.increment")
        .into_iter()
        .filter(|candidate| &source[candidate.span.clone()] == "n")
        .collect();
    let mutants = into_definitions(&file, found);
    let occurrences = mutants.iter().map(|mutant| mutant.occurrence).collect::<Vec<_>>();

    assert_eq!(occurrences, vec![0, 1]);
}

/// The cached per-span normalized text must produce exactly the identity a fresh, uncached
/// normalization of the same site's bytes would — for every mutant the site offers, not just the
/// first one to reach the cache.
#[test]
fn cached_normalization_matches_a_direct_recomputation_for_every_replacement_at_a_site() {
    let source = "fn f() -> Result<i32, MyError> { Ok(1) }";
    let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
    let found = with_errors(source, &["MyError::Io", "MyError::Eof", "MyError::Closed"]);

    // Independently recomputed, from the same source bytes, with no cache in the loop.
    let expected: Vec<MutantId> = found
        .iter()
        .map(|candidate| {
            let text = file.slice(&candidate.span);
            let normalized = normalize_site_text(text);

            mutant_id_with_discriminator(
                &file.path,
                &candidate.item_path,
                candidate.mutator,
                &normalized,
                SiteIndex::new(0, candidate.replacement_index),
                (candidate.mutator == "fn_value.err_with").then_some(candidate.replacement.as_str()),
            )
        })
        .collect();

    let actual: Vec<MutantId> = into_definitions(&file, found).into_iter().map(|mutant| mutant.id).collect();

    assert_eq!(actual, expected);
}

#[test]
fn named_error_identity_changes_with_text_and_order() {
    let source = "fn f() -> Result<i32, MyError> { Ok(1) }";
    let identify = |errors: &[&str]| {
        let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();

        into_definitions(&file, with_errors(source, errors))
            .into_iter()
            .map(|mutant| (mutant.replacement.to_string(), mutant.id))
            .collect::<crate::HashMap<_, _>>()
    };
    let original = identify(&["MyError::Io", "MyError::Eof"]);
    let changed = identify(&["MyError::Io", "MyError::Closed"]);
    let reordered = identify(&["MyError::Eof", "MyError::Io"]);

    assert_ne!(original["Err(MyError::Eof)"], changed["Err(MyError::Closed)"]);
    assert_ne!(original["Err(MyError::Io)"], reordered["Err(MyError::Io)"]);
    assert_ne!(original["Err(MyError::Eof)"], reordered["Err(MyError::Eof)"]);
}

#[test]
fn each_named_error_value_becomes_its_own_mutant() {
    let found = with_errors("fn f() -> Result<i32, MyError> { Ok(1) }", &["MyError::Io", "MyError::Eof"]);

    let replacements: Vec<&str> = found.iter().map(|c| c.replacement.as_str()).collect();

    assert_eq!(replacements, vec!["Err(MyError::Io)", "Err(MyError::Eof)"]);
    assert!(found.iter().all(|c| c.mutator == "fn_value.err_with"));
}

#[test]
fn named_error_values_only_reach_functions_returning_result() {
    let found = with_errors("fn f() -> i32 { 1 }", &["MyError::Io"]);

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn naming_no_error_values_produces_no_error_mutants() {
    let found = with_errors("fn f() -> Result<i32, MyError> { Ok(1) }", &[]);

    assert!(found.is_empty(), "{found:?}");
}

/// One operator's source, the selection that reaches it, and the exact replacements it must emit.
type OperatorCase = (&'static str, &'static str, &'static [(&'static str, &'static str)]);

/// Every binary and compound-assignment operator, paired with the exact `(mutator, replacement)`
/// set it must produce.
///
/// The replacement is the text of the *whole* expression, which is why the operands appear: a
/// mutant is a `(span, text)` pair over the entire construct, not a patched operator token.
const OPERATOR_ORACLE: &[OperatorCase] = &[
    (
        "fn f(a: i32, b: i32) -> bool { a < b }",
        "relational",
        &[("relational.lt_to_le", "(a) <= (b)"), ("relational.lt_to_gt", "(a) > (b)")],
    ),
    (
        "fn f(a: i32, b: i32) -> bool { a <= b }",
        "relational",
        &[("relational.le_to_lt", "(a) < (b)"), ("relational.le_to_ge", "(a) >= (b)")],
    ),
    (
        "fn f(a: i32, b: i32) -> bool { a > b }",
        "relational",
        &[("relational.gt_to_ge", "(a) >= (b)"), ("relational.gt_to_lt", "(a) < (b)")],
    ),
    (
        "fn f(a: i32, b: i32) -> bool { a >= b }",
        "relational",
        &[("relational.ge_to_gt", "(a) > (b)"), ("relational.ge_to_le", "(a) <= (b)")],
    ),
    (
        "fn f(a: i32, b: i32) -> bool { a == b }",
        "relational",
        &[("relational.eq_to_ne", "(a) != (b)")],
    ),
    (
        "fn f(a: i32, b: i32) -> bool { a != b }",
        "relational",
        &[("relational.ne_to_eq", "(a) == (b)")],
    ),
    (
        "fn f(a: i32, b: i32) -> i32 { a + b }",
        "arith",
        &[("arith.add_to_sub", "(a) - (b)"), ("arith.add_to_mul", "(a) * (b)")],
    ),
    (
        "fn f(a: i32, b: i32) -> i32 { a - b }",
        "arith",
        &[("arith.sub_to_add", "(a) + (b)"), ("arith.sub_to_div", "(a) / (b)")],
    ),
    (
        "fn f(a: i32, b: i32) -> i32 { a * b }",
        "arith",
        &[("arith.mul_to_div", "(a) / (b)"), ("arith.mul_to_add", "(a) + (b)")],
    ),
    (
        "fn f(a: i32, b: i32) -> i32 { a / b }",
        "arith",
        &[("arith.div_to_mul", "(a) * (b)"), ("arith.div_to_rem", "(a) % (b)")],
    ),
    (
        "fn f(a: i32, b: i32) -> i32 { a % b }",
        "arith",
        &[
            ("arith.rem_to_div", "(a) / (b)"),
            ("arith.rem_to_mul", "(a) * (b)"),
            ("arith.rem_to_add", "(a) + (b)"),
        ],
    ),
    (
        "fn f(a: i32, b: i32) -> i32 { a & b }",
        "bitwise",
        &[("bitwise.and_to_or", "(a) | (b)"), ("bitwise.and_to_xor", "(a) ^ (b)")],
    ),
    (
        "fn f(a: i32, b: i32) -> i32 { a | b }",
        "bitwise",
        &[("bitwise.or_to_and", "(a) & (b)")],
    ),
    (
        "fn f(a: i32, b: i32) -> i32 { a ^ b }",
        "bitwise",
        &[("bitwise.xor_to_and", "(a) & (b)")],
    ),
    (
        "fn f(a: i32, b: i32) -> i32 { a << b }",
        "shift",
        &[("shift.shl_to_shr", "(a) >> (b)")],
    ),
    (
        "fn f(a: i32, b: i32) -> i32 { a >> b }",
        "shift",
        &[("shift.shr_to_shl", "(a) << (b)")],
    ),
    (
        "fn f(x: bool, y: bool) -> bool { x && y }",
        "logical",
        &[
            ("logical.and_to_or", "(x) || (y)"),
            ("logical.and_remove_left", "(y)"),
            ("logical.and_remove_right", "(x)"),
        ],
    ),
    (
        "fn f(x: bool, y: bool) -> bool { x || y }",
        "logical",
        &[
            ("logical.or_to_and", "(x) && (y)"),
            ("logical.or_remove_left", "(y)"),
            ("logical.or_remove_right", "(x)"),
        ],
    ),
    (
        "fn f(a: &mut i32, b: i32) { *a += b; }",
        "assign",
        &[("assign.add_to_sub", "*a -= (b)"), ("assign.add_to_mul", "*a *= (b)")],
    ),
    (
        "fn f(a: &mut i32, b: i32) { *a -= b; }",
        "assign",
        &[("assign.sub_to_add", "*a += (b)")],
    ),
    (
        "fn f(a: &mut i32, b: i32) { *a *= b; }",
        "assign",
        &[("assign.mul_to_div", "*a /= (b)")],
    ),
    (
        "fn f(a: &mut i32, b: i32) { *a /= b; }",
        "assign",
        &[("assign.div_to_mul", "*a *= (b)")],
    ),
    (
        "fn f(a: &mut i32, b: i32) { *a %= b; }",
        "assign",
        &[("assign.rem_to_div", "*a /= (b)")],
    ),
    (
        "fn f(a: &mut i32, b: i32) { *a &= b; }",
        "assign",
        &[("assign.and_to_or", "*a |= (b)")],
    ),
    (
        "fn f(a: &mut i32, b: i32) { *a |= b; }",
        "assign",
        &[("assign.or_to_and", "*a &= (b)")],
    ),
    (
        "fn f(a: &mut i32, b: i32) { *a ^= b; }",
        "assign",
        &[("assign.xor_to_and", "*a &= (b)")],
    ),
    (
        "fn f(a: &mut i32, b: i32) { *a <<= b; }",
        "assign",
        &[("assign.shl_to_shr", "*a >>= (b)")],
    ),
    (
        "fn f(a: &mut i32, b: i32) { *a >>= b; }",
        "assign",
        &[("assign.shr_to_shl", "*a <<= (b)")],
    ),
];

/// The mutation operators are the product, so the token each one emits is part of its contract and
/// not an implementation detail.
///
/// Checking these families by mutator *name* alone — which is all that happened before — lets a
/// wrong or swapped replacement token through untouched: the tool would emit a `<=` mutant, label
/// it `lt_to_gt`, and report a survivor against an edit it never made. Worse, a swap can collapse
/// two entries onto the same token, silently turning two mutants into one duplicate. The oracle is
/// therefore the exact `(mutator, replacement)` set, asserted for every entry in the table.
#[test]
fn every_binary_and_compound_assignment_operator_emits_the_replacement_its_name_promises() {
    for (source, ops, expected) in OPERATOR_ORACLE {
        let mut found: Vec<(&str, String)> = candidates(source, ops)
            .into_iter()
            .map(|candidate| (candidate.mutator, candidate.replacement.to_string()))
            .collect();

        let mut expected: Vec<(&str, String)> = expected
            .iter()
            .map(|(mutator, replacement)| (*mutator, (*replacement).to_owned()))
            .collect();

        found.sort_unstable();
        expected.sort_unstable();

        assert_eq!(found, expected, "{source}");
    }
}

/// The table is only worth pinning if it is the whole table: an entry deleted from
/// `binary_replacements` would otherwise vanish from both the code and its oracle at once.
#[test]
fn the_operator_oracle_covers_every_replacement_the_tables_offer() {
    let pairs: usize = OPERATOR_ORACLE.iter().map(|(_, _, expected)| expected.len()).sum();

    assert_eq!(OPERATOR_ORACLE.len(), 28, "one row per binary and compound-assignment operator");
    assert_eq!(pairs, 44, "one assertion per operator substitution");
}

#[test]
fn unselected_mutators_produce_nothing() {
    assert_eq!(mutators("fn f(a: i32, b: i32) -> bool { a < b }", "arith").len(), 0);
}

#[test]
fn spans_cover_the_whole_binary_expression() {
    let source = "fn f(a: i32, b: i32) -> bool { a < b }";
    let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
    let found = collect(&file, &Selection::parse("relational").unwrap());

    assert_eq!(file.slice(&found[0].span), "a < b");
}

#[test]
fn nested_binary_expressions_are_all_found() {
    let found = mutators("fn f(a: i32, b: i32, c: i32) -> i32 { a + b * c }", "arith");

    assert!(found.contains(&"arith.add_to_sub"));
    assert!(found.contains(&"arith.mul_to_div"));
}

#[test]
fn candidates_come_back_in_source_order() {
    let source = "fn f(a: i32, b: i32) -> i32 { let x = a - b; x * a }";
    let found = candidates(source, "arith");

    for pair in found.windows(2) {
        assert!(pair.len() > 1);
        assert!(pair[0].span.start <= pair[1].span.start);
    }
}

#[test]
fn the_largest_integer_literal_does_not_overflow() {
    // `i64::MAX` has no increment. Computing one unchecked panics in a debug build and wraps to
    // `i64::MIN` in a release build, which would offer a "+1" mutant that is smaller than the
    // literal it replaces.
    let found = mutators("fn f() -> i64 { 9223372036854775807 }", "literal");

    assert!(found.contains(&"literal.int_decrement"), "{found:?}");
    assert!(!found.contains(&"literal.int_increment"), "{found:?}");
}

#[test]
fn item_paths_include_the_enclosing_function() {
    let found = candidates("fn outer(a: i32) -> i32 { a + 1 }", "arith.add_to_sub");

    assert_eq!(&*found[0].item_path, "outer");
}

#[test]
fn item_paths_include_module_impl_and_method() {
    let source = "mod m { struct S; impl S { fn go(&self, a: i32) -> i32 { a + 1 } } }";
    let found = candidates(source, "arith.add_to_sub");

    assert_eq!(&*found[0].item_path, "m::S::go");
    assert!(found[0].trait_impl.is_none());
}

#[test]
fn item_paths_distinguish_trait_defaults_from_each_other_and_free_functions() {
    let source = "fn f() -> i32 { 1 + 2 }
        trait First { fn f() -> i32 { 1 + 2 } }
        trait Second { fn f() -> i32 { 1 + 2 } }";
    let found = candidates(source, "arith.add_to_sub");
    let mut paths: Vec<&str> = found.iter().map(|candidate| &*candidate.item_path).collect();

    paths.sort_unstable();

    assert_eq!(paths, vec!["First::f", "Second::f", "f"]);
}

#[test]
fn impl_paths_retain_qualification_generics_and_references() {
    let source = "struct S;
        impl a::S { fn go(&self) -> i32 { 1 + 1 } }
        impl b::S { fn go(&self) -> i32 { 2 + 2 } }
        impl S<u8> { fn go(&self) -> i32 { 3 + 3 } }
        impl S<u16> { fn go(&self) -> i32 { 4 + 4 } }
        impl S { fn go(&self) -> i32 { 5 + 5 } }
        trait Go { fn go(&self) -> i32; }
        impl Go for &S { fn go(&self) -> i32 { 6 + 6 } }
        impl Go for S { fn go(&self) -> i32 { 7 + 7 } }";
    let found = candidates(source, "arith.add_to_sub");
    let paths: Vec<&str> = found.iter().map(|candidate| &*candidate.item_path).collect();

    assert_eq!(
        paths,
        vec![
            "a::S::go",
            "b::S::go",
            "S<u8>::go",
            "S<u16>::go",
            "S::go",
            "<&S as Go>::go",
            "<S as Go>::go",
        ]
    );
}

#[test]
fn impl_identities_survive_reordering_across_qualified_instantiated_and_reference_self_types() {
    let first = "impl a::S { fn go(&self) -> i32 { 1 + 1 } }
        impl S<u8> { fn go(&self) -> i32 { 1 + 1 } }
        impl S<u16> { fn go(&self) -> i32 { 1 + 1 } }
        trait Go { fn go(&self) -> i32; }
        impl Go for &S { fn go(&self) -> i32 { 1 + 1 } }
        impl Go for S { fn go(&self) -> i32 { 1 + 1 } }";
    let second = "trait Go { fn go(&self) -> i32; }
        impl Go for S { fn go(&self) -> i32 { 1 + 1 } }
        impl Go for &S { fn go(&self) -> i32 { 1 + 1 } }
        impl S<u16> { fn go(&self) -> i32 { 1 + 1 } }
        impl S<u8> { fn go(&self) -> i32 { 1 + 1 } }
        impl a::S { fn go(&self) -> i32 { 1 + 1 } }";

    let identities = |source: &str| {
        let file = SourceFile::parse("test.rs", source.to_owned()).expect("the fixture parses");
        let selection = Selection::parse("arith.add_to_sub").expect("the mutator exists");
        let mut ids: Vec<(String, String)> = into_definitions(&file, collect(&file, &selection))
            .into_iter()
            .map(|mutant| (mutant.item_path.to_string(), mutant.id.to_string()))
            .collect();

        ids.sort_unstable();
        ids
    };

    let before = identities(first);
    let after = identities(second);

    assert_eq!(
        before, after,
        "every qualified, instantiated, or reference self type must keep its own id regardless of \
         impl block order"
    );
    assert_eq!(before.len(), 5, "each distinct self type must produce its own entry, not share one");
}

#[test]
fn impl_identities_preserve_word_boundaries_when_blocks_are_reordered() {
    let first = "trait Marker {}
        trait Subject { fn f(&self) -> i32; }
        struct dynMarker;
        impl Subject for dyn Marker { fn f(&self) -> i32 { 1 + 1 } }
        impl Subject for dynMarker { fn f(&self) -> i32 { 1 + 1 } }";
    let second = "trait Marker {}
        trait Subject { fn f(&self) -> i32; }
        struct dynMarker;
        impl Subject for dynMarker { fn f(&self) -> i32 { 1 + 1 } }
        impl Subject for dyn Marker { fn f(&self) -> i32 { 1 + 1 } }";

    let identities = |source: &str| {
        let file = SourceFile::parse("test.rs", source.to_owned()).expect("the fixture parses");
        let selection = Selection::parse("arith.add_to_sub").expect("the mutator exists");
        let mut ids: Vec<(String, String)> = into_definitions(&file, collect(&file, &selection))
            .into_iter()
            .map(|mutant| (mutant.item_path.to_string(), mutant.id.to_string()))
            .collect();

        ids.sort_unstable();
        ids
    };

    let before = identities(first);

    assert_eq!(before, identities(second));
    assert_ne!(before[0].0, before[1].0);
    assert_ne!(before[0].1, before[1].1);
}

#[test]
fn trait_implementation_paths_keep_identical_methods_stable_when_reordered() {
    let first = "struct S;
        trait First { fn f(&self) -> i32; }
        trait Second { fn f(&self) -> i32; }
        impl S { fn f(&self) -> i32 { 1 + 2 } }
        impl First for S { fn f(&self) -> i32 { 1 + 2 } }
        impl Second for S { fn f(&self) -> i32 { 1 + 2 } }";
    let second = "struct S;
        trait First { fn f(&self) -> i32; }
        trait Second { fn f(&self) -> i32; }
        impl S { fn f(&self) -> i32 { 1 + 2 } }
        impl Second for S { fn f(&self) -> i32 { 1 + 2 } }
        impl First for S { fn f(&self) -> i32 { 1 + 2 } }";

    let identities = |source: &str| {
        let file = SourceFile::parse("test.rs", source.to_owned()).expect("the fixture parses");
        let selection = Selection::parse("arith.add_to_sub").expect("the mutator exists");
        let mut ids: Vec<(String, String)> = into_definitions(&file, collect(&file, &selection))
            .into_iter()
            .map(|mutant| (mutant.item_path.to_string(), mutant.id.to_string()))
            .collect();

        ids.sort_unstable();
        ids
    };

    let before = identities(first);
    let after = identities(second);
    let paths: Vec<&str> = before.iter().map(|(path, _id)| path.as_str()).collect();

    assert_eq!(before, after, "each trait method keeps its id when implementation order changes");
    assert!(paths.contains(&"S::f"), "{paths:?}");
    assert!(paths.contains(&"<S as First>::f"), "{paths:?}");
    assert!(paths.contains(&"<S as Second>::f"), "{paths:?}");
}

#[test]
fn trait_implementations_record_the_terminal_trait_name() {
    let source = "struct A; struct B; struct C;
        impl Debug for A { fn fmt(&self) -> i32 { 1 + 1 } }
        impl fmt::Debug for B { fn fmt(&self) -> i32 { 2 + 2 } }
        impl core::fmt::Debug for C { fn fmt(&self) -> i32 { 3 + 3 } }
        fn outside() -> i32 { 4 + 4 }";
    let found = candidates(source, "arith.add_to_sub");

    assert_eq!(found.len(), 4);
    assert!(found[..3].iter().all(|candidate| candidate.trait_impl.as_deref() == Some("Debug")));
    assert!(found[3].trait_impl.is_none(), "trait context must not escape its implementation");
}

#[test]
fn test_functions_are_not_mutated() {
    let source = "#[test] fn t() { assert_eq!(1 + 1, 2); }";

    assert!(candidates(source, "arith").is_empty());
}

#[test]
fn test_impl_methods_are_not_mutated() {
    let source = "struct S; impl S { #[test] fn t(&self) { let _ = 1 + 1; } }";

    assert!(candidates(source, "arith").is_empty());
}

#[test]
fn cfg_test_modules_are_not_mutated() {
    let source = "#[cfg(test)] mod tests { fn helper(a: i32) -> i32 { a + 1 } }";

    assert!(candidates(source, "arith").is_empty());
}

#[test]
fn non_test_cfg_modules_are_mutated() {
    let source = "#[cfg(unix)] mod platform { fn helper(a: i32) -> i32 { a + 1 } }";

    assert_eq!(candidates(source, "arith.add_to_sub").len(), 1);
}

#[test]
fn a_compound_gate_that_only_a_test_build_satisfies_is_not_mutated() {
    // The parser this replaced looked only at the top level of the predicate, so `all(test, unix)`
    // read as an ordinary platform gate and the test helper below it entered the population.
    for source in [
        "#[cfg(all(test, unix))] mod tests { fn helper(a: i32) -> i32 { a + 1 } }",
        "#[cfg(all(unix, all(test, feature = \"x\")))] mod tests { fn helper(a: i32) -> i32 { a + 1 } }",
        "#[cfg(not(feature = \"x\"))] #[cfg(test)] mod tests { fn helper(a: i32) -> i32 { a + 1 } }",
    ] {
        assert!(candidates(source, "arith").is_empty(), "{source}");
    }
}

#[test]
fn a_gate_a_production_build_can_also_satisfy_is_still_mutated() {
    // `any(test, feature = "…")` holds whenever the feature does, so this code is compiled into the
    // library the run measures. Reading the bare `test` as decisive would drop every mutant in it.
    let source = "#[cfg(any(test, feature = \"runtime\"))] mod support { fn helper(a: i32) -> i32 { a + 1 } }";

    assert_eq!(candidates(source, "arith.add_to_sub").len(), 1);
}

#[test]
fn tokio_test_functions_are_not_mutated() {
    let source = "#[tokio::test] async fn t() { let _ = 1 + 1; }";

    assert!(candidates(source, "arith").is_empty());
}

#[test]
fn const_initializers_are_not_mutated() {
    // The encoding wraps expressions in an `if` over a function call, which const contexts
    // reject, so generating these would produce guaranteed compile failures.
    assert!(candidates("const N: i32 = 1 + 2;", "arith").is_empty());
    assert!(candidates("static N: i32 = 1 + 2;", "arith").is_empty());
}

#[test]
fn const_fn_bodies_are_not_mutated() {
    // Every expression inside a `const fn` is in a const context, not just the body value, so
    // the whole subtree has to stay inert. Mutating one of these compiles nowhere.
    assert!(candidates("const fn f(a: i32, b: i32) -> i32 { a + b }", "arith").is_empty());
    assert!(candidates("const fn f(a: usize, b: &[u8]) -> bool { a < b.len() }", "relational").is_empty());

    // A non-const function in the same file must still be mutated.
    let source = "const fn f(a: i32) -> i32 { a + 1 }\nfn g(a: i32) -> i32 { a + 2 }";

    assert!(!candidates(source, "arith").is_empty());
}

#[test]
fn a_plain_function_nested_in_a_const_fn_is_runtime_code() {
    // A `fn` written inside a `const fn` body is ordinary runtime code: a guard is legal there, and
    // the compiler accepts one. Only the enclosing `const fn` body is the const context. Treating
    // the nested body as const would splice a bare expression over the braces of a whole-body
    // `fn_value` mutant and mislabel its shape, which is a build failure blamed on the wrong site.
    let source = "const fn outer(len: usize, cap: usize) -> bool {\n    fn inner(x: usize) -> Option<usize> { if x > 0 { Some(x) } else { None } }\n    let _ = inner;\n    len > 0 && len <= cap\n}\n";
    let found = const_candidates(source, "logical,fn_value");

    let consts: Vec<&Candidate> = found.iter().filter(|candidate| candidate.shape == Shape::Const).collect();
    let runtime: Vec<&Candidate> = found.iter().filter(|candidate| candidate.shape != Shape::Const).collect();

    // The `&&` in `outer`'s body is a const-context site; the `None` inside `inner` is not.
    assert!(
        consts.iter().any(|candidate| candidate.mutator == "logical.and_to_or"),
        "the const fn body's `&&` is still a direct edit: {found:?}"
    );
    assert!(
        consts.iter().all(|candidate| candidate.mutator != "fn_value.none"),
        "a nested plain fn is not a const context: {found:?}"
    );
    assert!(
        runtime.iter().any(|candidate| candidate.mutator == "fn_value.none"),
        "the nested fn's Option body must stay a runtime mutant: {found:?}"
    );
}

#[test]
fn const_fns_off_by_default_leave_every_const_context_inert() {
    // The opt-in is a selection property, not a collector mode: the same source and the same
    // mutator selector produce nothing unless `--const-fns` reaches the selection, so a run that
    // never asked for the extra builds cannot pay for them.
    let source = "const fn f(a: usize, b: usize) -> bool { a > 0 && a <= b }";

    assert!(candidates(source, "logical").is_empty());
    assert!(candidates(source, "logical.and_to_or").is_empty());
    assert!(candidates(source, "all").is_empty());
}

#[test]
fn const_fns_offer_only_the_and_to_or_mutant_and_mark_it_as_a_direct_edit() {
    let source = "const fn f(a: usize, b: usize) -> bool { a > 0 && a <= b }";
    let found = const_candidates(source, "logical");

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].mutator, "logical.and_to_or");
    assert_eq!(found[0].shape, Shape::Const);
    assert_eq!(found[0].replacement.as_str(), "(a > 0) || (a <= b)");
}

#[test]
fn an_ordinary_function_keeps_its_runtime_mutants_beside_const_fns() {
    // Turning the const pass on must not change a single runtime candidate. Both halves of this
    // comparison use the same source; only the selection differs.
    let source = "fn f(a: usize, b: usize) -> bool { a > 0 && a <= b }";
    let plain = candidates(source, "logical");
    let with_const = const_candidates(source, "logical");

    assert!(!plain.is_empty());
    assert_eq!(
        plain
            .iter()
            .map(|candidate| (candidate.mutator, candidate.shape))
            .collect::<Vec<_>>(),
        with_const
            .iter()
            .map(|candidate| (candidate.mutator, candidate.shape))
            .collect::<Vec<_>>()
    );
}

#[test]
fn a_const_fn_body_returning_option_offers_only_the_none_substitution() {
    // `fn_value.none` is the one whole-body mutant that needs no guard, so it is the only family
    // that survives the const context. The substitution writes a block, because the span being
    // replaced is the body block itself rather than something inside it.
    let source = "const fn decode(a: u8) -> Option<u8> { if a > 9 { return None; } Some(a) }";
    let found = const_candidates(source, "fn_value");

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].mutator, "fn_value.none");
    assert_eq!(found[0].shape, Shape::Const);
    assert_eq!(found[0].replacement.as_str(), "{ None }");

    // Every other function-value mutator the same signature would yield at runtime is absent.
    for mutator in ["fn_value.some", "fn_value.some_default", "fn_value.default"] {
        assert!(!found.iter().any(|candidate| candidate.mutator == mutator), "{mutator}: {found:?}");
    }
}

#[test]
fn a_const_fn_returning_nothing_optionable_emits_no_function_value_mutant() {
    // A `const fn` returning a type with no `None` gets nothing from the const function-value
    // family, because the one shape it can apply does not exist there.
    let found = const_candidates("const fn twice(a: u8) -> u8 { a + a }", "fn_value");

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn const_generics_and_const_blocks_stay_inert_with_const_fns_on() {
    // Only a `const fn` body is applied as a direct edit. A const generic argument, a const block
    // and a literal initializer still hold no guard, and the pass never reaches them.
    assert!(const_candidates("struct Grid(Matrix<3>);", "literal").is_empty());
    assert!(const_candidates("const N: i32 = 1 + 2;", "arith").is_empty());
    assert!(const_candidates("fn f() { let _ = const { 1 + 2 }; }", "arith").is_empty());

    // The element of an array value is an ordinary runtime expression and stays mutable, which is
    // what shows the inertness above is about the const positions and not about the whole item.
    assert!(!const_candidates("fn f() -> [u8; 4] { [7; 4] }", "literal").is_empty());
}

#[test]
fn array_lengths_in_types_are_not_mutated() {
    // `[u8; 200]` in a type is a const context, and the guard is a function call. This is not
    // the same position as the length in the *value* `[0u8; 32]`, which was already inert, and
    // the difference cost a real crate a build that could not compile and could not be blamed
    // on any one mutant.
    assert!(candidates("struct Pairs([u8; 200]);", "literal").is_empty());
    assert!(candidates("struct Pairs([u8; 100 * 2]);", "arith").is_empty());
    assert!(candidates("fn f() -> [u8; 4] { todo!() }", "literal").is_empty());
    assert!(candidates("fn f(a: [u8; 4]) -> usize { a.len() }", "literal").is_empty());

    // The element of an array *value* is an ordinary expression and must stay mutable; it is
    // only the length beside it that cannot hold a guard.
    assert!(!candidates("fn f() -> [u8; 4] { [7; 4] }", "literal").is_empty());
    assert!(candidates("type Row = [u8; 16];", "literal").is_empty());
}

#[test]
fn const_generic_arguments_are_not_mutated() {
    // Same reason as an array length: the argument is a const expression, and it can sit
    // arbitrarily deep inside a type.
    assert!(candidates("struct Grid(Matrix<3>);", "literal").is_empty());
    assert!(candidates("fn f() -> Wrapper<Inner<8>> { todo!() }", "literal").is_empty());
}

#[test]
fn a_value_beside_an_inert_type_is_still_mutated() {
    // Making types inert must not swallow the function they belong to; the array length is a
    // const context but the body around it is ordinary code.
    let source = "fn f(a: [u8; 4], b: i32) -> i32 { b + 1 }";

    assert!(!candidates(source, "arith").is_empty());
}

#[test]
fn macro_interiors_are_not_mutated() {
    let source = "fn f() { println!(\"{}\", 1 + 2); }";

    assert!(candidates(source, "arith").is_empty());
}

#[test]
fn if_conditions_can_be_negated() {
    let source = "fn f(a: bool) -> i32 { if a { 1 } else { 2 } }";
    let found = mutators(source, "cond.negate");

    assert_eq!(found, vec!["cond.negate"]);
}

#[test]
fn a_negated_condition_is_parenthesized() {
    // `!` binds tighter than any binary operator, so `!a == b` is a different expression that
    // usually does not even type-check.
    let source = "fn f(a: i32, b: i32) -> i32 { if a == b { 1 } else { 2 } }";
    let found = candidates(source, "cond.negate");

    assert_eq!(found[0].replacement, "!(a == b)");
}

#[test]
fn removing_a_unary_operator_leaves_the_operand() {
    let found = candidates("fn f(a: i32) -> i32 { -a }", "unary.remove_neg");

    assert_eq!(found[0].replacement, "a");
}

#[test]
fn if_let_conditions_are_left_alone() {
    let source = "fn f(a: Option<i32>) -> i32 { if let Some(x) = a { x } else { 2 } }";

    assert!(candidates(source, "cond").is_empty());
}

#[test]
fn while_conditions_can_be_negated() {
    let source = "fn f(mut a: i32) { while a > 0 { a -= 1; } }";
    let found = mutators(source, "cond.negate");

    assert_eq!(found, vec!["cond.negate"]);
}

#[test]
fn integer_literals_yield_boundary_replacements() {
    let found = mutators("fn f() -> i32 { 5 }", "literal");

    assert!(found.contains(&"literal.int_to_zero"));
    assert!(found.contains(&"literal.int_to_one"));
    assert!(found.contains(&"literal.int_increment"));
    assert!(found.contains(&"literal.int_decrement"));
}

#[test]
fn a_literal_zero_is_not_replaced_by_zero() {
    let found = mutators("fn f() -> i32 { 0 }", "literal");

    assert!(!found.contains(&"literal.int_to_zero"));
}

#[test]
fn a_literal_one_is_not_replaced_by_one() {
    let found = mutators("fn f() -> i32 { 1 }", "literal");

    assert!(!found.contains(&"literal.int_to_one"));
}

#[test]
fn an_error_type_from_another_crate_is_not_given_a_default() {
    for source in [
        "fn f() -> Result<u8, std::io::Error> { todo!() }",
        "use std::io; fn f() -> Result<u8, io::Error> { todo!() }",
        "use std::io::Error; fn f() -> Result<u8, Error> { todo!() }",
        "use anyhow::Error; fn f() -> Result<u8, Error> { todo!() }",
    ] {
        let found = candidates(source, "fn_value");
        let texts: Vec<&str> = found.iter().map(|c| c.replacement.as_str()).collect();

        assert!(!texts.contains(&"Err(Default::default())"), "{source}: {texts:?}");
    }
}

#[test]
fn an_ok_is_not_flipped_to_an_error_the_signature_cannot_default() {
    let found = mutators("use std::io; fn f() -> Result<u8, io::Error> { Ok(1) }", "result");

    assert!(!found.contains(&"result.ok_to_err"), "{found:?}");
}

#[test]
fn an_ok_is_not_flipped_without_positive_workspace_default_evidence() {
    let found = mutators("fn f() -> Result<u8, crate::Error> { Ok(1) }", "result");

    assert!(!found.contains(&"result.ok_to_err"), "{found:?}");
}

#[test]
fn an_ok_inside_an_unresolved_result_alias_is_withheld() {
    let found = mutators("fn f() -> Result<u8> { Ok(1) }", "result");

    assert!(!found.contains(&"result.ok_to_err"), "{found:?}");
}

#[test]
fn a_workspace_error_type_needs_positive_default_evidence() {
    for source in [
        "fn f() -> Result<u8, crate::Error> { todo!() }",
        "fn f() -> Result<u8, super::Error> { todo!() }",
        "fn f() -> Result<u8, MyError> { todo!() }",
    ] {
        let found = candidates(source, "fn_value");
        let texts: Vec<&str> = found.iter().map(|c| c.replacement.as_str()).collect();

        assert!(!texts.contains(&"Err(Default::default())"), "{source}: {texts:?}");
    }
}

#[test]
fn the_one_formatting_error_that_does_have_a_default_keeps_its_mutant() {
    for source in [
        "fn f() -> Result<u8, core::fmt::Error> { todo!() }",
        "use core::fmt; fn f() -> Result<u8, fmt::Error> { todo!() }",
        "use core::fmt::Error; fn f() -> Result<u8, Error> { todo!() }",
    ] {
        let found = candidates(source, "fn_value");
        let texts: Vec<&str> = found.iter().map(|c| c.replacement.as_str()).collect();

        assert!(texts.contains(&"Err(Default::default())"), "{source}: {texts:?}");
    }
}

#[test]
fn a_small_literal_is_not_mutated_to_the_same_value_twice() {
    for source in ["fn f() -> i32 { 0 }", "fn f() -> i32 { 1 }", "fn f() -> i32 { 2 }"] {
        let found = candidates(source, "literal");
        let mut edits: Vec<(usize, usize, &str)> = found.iter().map(|c| (c.span.start, c.span.end, c.replacement.as_str())).collect();
        let count = edits.len();

        edits.sort_unstable();
        edits.dedup();
        assert_eq!(edits.len(), count, "{source} produced a duplicate edit");
    }
}

#[test]
fn a_collision_keeps_the_perturbation_rather_than_the_value() {
    let found = mutators("fn f() -> i32 { 0 }", "literal");

    assert!(found.contains(&"literal.int_increment"));
    assert!(!found.contains(&"literal.int_to_one"));
}

#[test]
fn a_collision_still_yields_a_mutant_when_only_the_value_mutator_is_selected() {
    let found = mutators("fn f() -> i32 { 0 }", "literal.int_to_one");

    assert_eq!(found, vec!["literal.int_to_one"]);
}

#[test]
fn increment_replacements_are_the_neighbouring_values() {
    let found = candidates("fn f() -> i32 { 5 }", "literal.int_increment,literal.int_decrement");
    let mut replacements: Vec<&str> = found.iter().map(|c| c.replacement.as_str()).collect();

    replacements.sort_unstable();
    assert_eq!(replacements, vec!["4", "6"]);
}

#[test]
fn an_explicitly_unsigned_zero_is_not_decremented_below_its_range() {
    assert!(candidates("fn f() -> u32 { 0u32 }", "literal.int_decrement").is_empty());
}

#[test]
fn an_unsuffixed_zero_keeps_its_decrement_candidate() {
    let found = candidates("fn f() -> i32 { 0 }", "literal.int_decrement");

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].replacement, "-1");
}

#[test]
fn an_unsuffixed_zero_in_a_written_unsigned_context_is_not_decremented() {
    for source in [
        "fn f() -> usize { 0 }",
        "fn f() -> usize { return (0); }",
        "fn f() -> usize { (0 as usize) }",
        "fn f(c: bool) -> usize { if c { 0 } else { 1 } }",
        "fn f(n: i32) -> usize { match n { 0 => 0, _ => 1 } }",
        "fn f() { let count: u32 = 0; g(count); }",
    ] {
        let found = candidates(source, "literal.int_decrement");

        assert!(found.iter().all(|candidate| candidate.replacement != "-1"), "{source}: {found:?}");
    }
}

#[test]
fn an_unsuffixed_zero_in_a_standard_unsigned_constructor_is_not_decremented() {
    for source in [
        "fn f() { std::time::Duration::from_secs(0); }",
        "use core::time::Duration; fn f() { Duration::new(0, 0); }",
        "use std::num::NonZeroU32; fn f() { NonZeroU32::new(0); }",
        "fn f() { core::sync::atomic::AtomicUsize::new(0); }",
        "fn f() { char::from_u32(0); }",
    ] {
        let found = candidates(source, "literal.int_decrement");

        assert!(found.iter().all(|candidate| candidate.replacement != "-1"), "{source}: {found:?}");
    }
}

#[test]
fn an_unknown_same_named_constructor_keeps_its_zero_decrement() {
    let source = "use crate::time::Duration; fn f() { Duration::from_secs(0); }";
    let found = candidates(source, "literal.int_decrement");

    assert_eq!(
        found.iter().filter(|candidate| candidate.replacement == "-1").count(),
        1,
        "{found:?}"
    );
}

#[test]
fn zero_decrement_is_preserved_for_signed_and_unknown_contexts() {
    for source in [
        "fn f() -> i32 { 0 }",
        "fn f() { let offset: isize = 0; g(offset); }",
        "fn f() { g(0); }",
        "fn f(n: i32) -> usize { if n < 0 { 1 } else { 2 } }",
    ] {
        let found = candidates(source, "literal.int_decrement");

        assert_eq!(
            found.iter().filter(|candidate| candidate.replacement == "-1").count(),
            1,
            "{source}: {found:?}"
        );
    }
}

#[test]
fn default_selection_keeps_proven_signed_zero_decrements_and_withholds_unknown_ones() {
    let signed = SourceFile::parse("test.rs", "fn f() -> i32 { 0 }".to_owned()).unwrap();
    let unknown = SourceFile::parse("test.rs", "fn f() { unknown(0); }".to_owned()).unwrap();
    let selection = Selection::default_preset();

    let signed = collect(&signed, &selection);
    let unknown = collect(&unknown, &selection);

    assert!(
        signed
            .iter()
            .any(|candidate| candidate.mutator == "literal.int_decrement" && candidate.confidence == Confidence::Proven)
    );
    assert!(
        unknown
            .iter()
            .all(|candidate| candidate.mutator != "literal.int_decrement" || candidate.replacement != "-1")
    );
}

#[test]
fn confidence_filtering_does_not_reassign_common_mutant_ids() {
    let source = "fn f() { external(0); let n: i32 = 0; consume(n); }";
    let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
    let defaults = into_definitions(&file, collect(&file, &Selection::default_preset()));
    let explicit = into_definitions(&file, collect(&file, &Selection::parse("literal.int_decrement").unwrap()));
    let common = defaults
        .iter()
        .find(|mutant| mutant.mutator.as_ref() == "literal.int_decrement")
        .expect("the proven decrement remains in the default population");
    let explicit_common = explicit
        .iter()
        .find(|mutant| mutant.site.span == common.site.span)
        .expect("the explicit population contains the common site");

    assert_eq!(explicit.len(), 2, "{explicit:?}");
    assert_eq!(common.occurrence, 1);
    assert_eq!(common.id, explicit_common.id);
}

#[test]
fn explicit_selection_restores_unknown_zero_decrements_as_optimistic() {
    let found = candidates("fn f() { unknown(0); }", "literal.int_decrement");

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].confidence, Confidence::Optimistic);
}

#[test]
fn unresolved_default_returns_are_withheld_under_default_and_explicit_selection() {
    let file = SourceFile::parse("test.rs", "fn f() -> dependency::Value { original() }".to_owned()).unwrap();
    let default_candidates = collect(&file, &Selection::default_preset());
    let explicit_candidates = collect(&file, &Selection::parse("fn_value.default").unwrap());

    assert!(default_candidates.is_empty(), "{default_candidates:?}");
    assert!(explicit_candidates.is_empty(), "{explicit_candidates:?}");
}

#[test]
fn explicitly_stated_defaults_do_not_require_generated_default_evidence() {
    let found = candidates(
        "#[gamma::value(Default::default())] fn f() -> dependency::Value { original() }",
        "fn_value",
    );
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].mutator, "fn_value.stated");
    assert_eq!(found[0].replacement, "Default::default()");
    assert_eq!(found[0].confidence, Confidence::Explicit);
}

#[test]
fn foreign_type_does_not_borrow_same_named_local_default_evidence() {
    let file = SourceFile::parse("test.rs", "struct Value;\nfn f() -> dependency::Value { original() }".to_owned()).unwrap();
    let found = collect(&file, &Selection::parse("fn_value.default").unwrap());

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn ambiguous_numeric_use_is_optional_and_classified_as_optimistic() {
    let source = "fn f(mut suggestions: Suggestions, normalized: Names) {
        for (requested_name, best) in &mut suggestions {
            consume((&normalized[requested_name], best));
        }
    }";
    let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
    let default_candidates = collect(&file, &Selection::default_preset());
    let explicit_candidates = collect(&file, &Selection::parse("expr.increment,expr.decrement").unwrap());

    assert!(
        default_candidates
            .iter()
            .all(|candidate| !matches!(candidate.mutator, "expr.increment" | "expr.decrement")),
        "{default_candidates:?}"
    );
    assert_eq!(explicit_candidates.len(), 2, "{explicit_candidates:?}");
    assert!(
        explicit_candidates
            .iter()
            .all(|candidate| candidate.confidence == Confidence::Optimistic)
    );
}

#[test]
fn numeric_associated_calls_require_primitive_path_provenance() {
    let source = "
        mod custom { pub struct u32; impl u32 { fn from<T>(value: T) -> Self { original() } } }
        fn f(value: Unknown) {
            consume(custom::u32::from(value));
            consume(std::primitive::u32::from(value));
        }
    ";
    let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
    let default_candidates = collect(&file, &Selection::default_preset());
    let explicit_candidates = collect(&file, &Selection::parse("expr.increment,expr.decrement").unwrap());

    let numeric = |candidate: &&Candidate| matches!(candidate.mutator, "expr.increment" | "expr.decrement");
    let default_numeric = default_candidates.iter().filter(numeric).collect::<Vec<_>>();
    let explicit_numeric = explicit_candidates.iter().filter(numeric).collect::<Vec<_>>();

    assert_eq!(default_numeric.len(), 2, "{default_numeric:?}");
    assert!(
        default_numeric.iter().all(|candidate| {
            &source[candidate.span.clone()] == "std::primitive::u32::from(value)" && candidate.confidence == Confidence::Proven
        }),
        "{default_numeric:?}"
    );
    assert_eq!(explicit_numeric.len(), 4, "{explicit_numeric:?}");
    assert!(
        explicit_numeric.iter().all(|candidate| {
            let original = &source[candidate.span.clone()];
            candidate.confidence
                == if original == "std::primitive::u32::from(value)" {
                    Confidence::Proven
                } else {
                    Confidence::Optimistic
                }
        }),
        "{explicit_numeric:?}"
    );
}

#[test]
fn numeric_associated_functions_and_nonzero_constants_are_optional() {
    for source in [
        "fn f() { consume(i64::cast_unsigned); }",
        "fn f() { consume(std::num::NonZeroU32::MAX); }",
        "use std::num::*; fn f() { consume(NonZeroU32::MAX); }",
    ] {
        let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
        let default_candidates = collect(&file, &Selection::default_preset());
        let explicit_candidates = collect(&file, &Selection::parse("expr.increment,expr.decrement").unwrap());

        assert!(
            default_candidates
                .iter()
                .all(|candidate| !matches!(candidate.mutator, "expr.increment" | "expr.decrement")),
            "{source}: {default_candidates:?}"
        );
        assert_eq!(explicit_candidates.len(), 2, "{source}: {explicit_candidates:?}");
        assert!(
            explicit_candidates
                .iter()
                .all(|candidate| candidate.confidence == Confidence::Optimistic),
            "{source}: {explicit_candidates:?}"
        );
    }
}

#[test]
fn filter_removal_requires_positive_iterator_evidence_by_default() {
    let source = "fn f(value: Unknown) -> Unknown { value.filter(|item| keep(item)) }";
    let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
    let default_candidates = collect(&file, &Selection::default_preset());
    let explicit_candidates = collect(&file, &Selection::parse("iter.remove_filter").unwrap());

    assert!(
        default_candidates.iter().all(|candidate| candidate.mutator != "iter.remove_filter"),
        "{default_candidates:?}"
    );
    assert_eq!(explicit_candidates.len(), 1, "{explicit_candidates:?}");
    assert_eq!(explicit_candidates[0].confidence, Confidence::Optimistic);

    let proven = SourceFile::parse(
        "test.rs",
        "fn f(value: impl Iterator<Item = u8>) -> impl Iterator<Item = u8> { value.filter(|item| *item > 0) }".to_owned(),
    )
    .unwrap();
    let proven_candidates = collect(&proven, &Selection::default_preset());

    assert!(
        proven_candidates
            .iter()
            .any(|candidate| candidate.mutator == "iter.remove_filter" && candidate.confidence == Confidence::Proven),
        "{proven_candidates:?}"
    );
}

#[test]
fn generic_standard_iterator_bounds_prove_filter_removal() {
    for source in [
        "fn f<T: std::iter::Iterator<Item = u8>>(value: T) { value.filter(keep); }",
        "fn f<T>(value: T) where T: core::iter::Iterator<Item = u8> { value.filter(keep); }",
        "mod std {} fn f(value: impl ::std::iter::Iterator<Item = u8>) { value.filter(keep); }",
    ] {
        let found = candidates(source, "@default");
        assert!(
            found
                .iter()
                .any(|candidate| candidate.mutator == "iter.remove_filter" && candidate.confidence == Confidence::Proven),
            "{source}: {found:?}"
        );
    }
}

#[test]
fn nested_functions_do_not_inherit_function_iterator_bounds() {
    let source = "
        trait Custom {
            fn filter(self, predicate: fn(u8) -> bool);
        }
        fn outer<T: std::iter::Iterator<Item = u8>>() {
            fn inner<T: Custom>(value: T) {
                value.filter(keep);
            }
        }
    ";

    assert!(
        candidates(source, "@default")
            .iter()
            .all(|candidate| candidate.mutator != "iter.remove_filter")
    );
    let explicit = candidates(source, "iter.remove_filter");
    assert_eq!(explicit.len(), 1, "{explicit:?}");
    assert_eq!(explicit[0].confidence, Confidence::Optimistic);
}

#[test]
fn shadowed_and_wildcard_iterator_traits_remain_optimistic() {
    for source in [
        "trait Iterator: Sized { fn filter(self, predicate: fn(u8) -> bool) -> bool; }
         fn f(value: impl Iterator) -> bool { value.filter(keep) }",
        "use dependency::*; fn f(value: impl Iterator) { value.filter(keep); }",
    ] {
        assert!(
            candidates(source, "@default")
                .iter()
                .all(|candidate| candidate.mutator != "iter.remove_filter"),
            "{source}"
        );
        let explicit = candidates(source, "iter.remove_filter");
        assert_eq!(explicit.len(), 1, "{source}: {explicit:?}");
        assert_eq!(explicit[0].confidence, Confidence::Optimistic);

        let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
        let defaults = Defaults::of(&file.ast);
        let fused = check_stated_and_collect_with(&file, &Selection::default_preset(), &CfgSet::unconditional(), &defaults)
            .expect("the iterator fixture has no stated-value fault");
        assert!(fused.iter().all(|candidate| candidate.mutator != "iter.remove_filter"));
    }
}

#[test]
fn wildcard_imports_do_not_leak_into_sibling_modules() {
    let source = "
        mod noisy {
            use dependency::*;
        }
        mod target {
            fn f(value: impl Iterator<Item = u8>) {
                value.filter(keep);
            }
        }
    ";
    let found = candidates(source, "@default");

    assert!(
        found
            .iter()
            .any(|candidate| candidate.mutator == "iter.remove_filter" && candidate.confidence == Confidence::Proven),
        "{found:?}"
    );
}

#[test]
fn block_local_imports_do_not_leak_into_sibling_functions() {
    let source = "
        mod other { pub trait Iterator {} }
        fn unrelated() { use crate::other::Iterator; }
        fn target(value: impl Iterator<Item = u8>) {
            value.filter(keep);
        }
    ";
    let found = candidates(source, "@default");

    assert!(
        found
            .iter()
            .any(|candidate| candidate.mutator == "iter.remove_filter" && candidate.confidence == Confidence::Proven),
        "{found:?}"
    );
}

#[test]
fn child_shadows_do_not_reinterpret_inherited_imports() {
    let source = "
        use std::vec::Vec;
        fn target(values: Vec<u8>) {
            mod std {}
            values.iter().filter(keep);
        }
    ";
    let found = candidates(source, "@default");

    assert!(
        found
            .iter()
            .any(|candidate| candidate.mutator == "iter.remove_filter" && candidate.confidence == Confidence::Proven),
        "{found:?}"
    );
}

#[test]
fn body_import_shadows_do_not_reinterpret_parameter_types() {
    let source = "
        use std::vec::Vec;
        mod other { pub struct Other; }
        fn target(values: Vec<u8>) {
            use crate::other::Other as Vec;
            values.iter().filter(keep);
        }
    ";
    let found = candidates(source, "@default");

    assert!(
        found
            .iter()
            .any(|candidate| candidate.mutator == "iter.remove_filter" && candidate.confidence == Confidence::Proven),
        "{found:?}"
    );
}

#[test]
fn root_imports_do_not_override_child_module_shadows() {
    let source = "
        use std::vec::Vec;
        mod child {
            struct Vec<T>(T);
            fn make() -> Vec<bool> {
                Vec(true)
            }
        }
    ";
    let found = candidates(source, "fn_value");
    let child = found
        .iter()
        .filter(|candidate| candidate.item_path.as_ref() == "child::make")
        .collect::<Vec<_>>();

    assert!(!child.is_empty(), "{found:?}");
    assert!(
        child.iter().all(|candidate| candidate.confidence == Confidence::Optimistic),
        "{found:?}"
    );
    assert!(child.iter().all(|candidate| candidate.replacement != "Vec::new()"), "{found:?}");
}

#[test]
fn unresolved_iterator_adapter_chains_remain_optimistic() {
    let source = "fn f(value: Unknown) -> Unknown { value.filter(keep).filter(keep) }";
    let default_candidates = candidates(source, "@default");
    let explicit_candidates = candidates(source, "iter.remove_filter");

    assert!(
        default_candidates.iter().all(|candidate| candidate.mutator != "iter.remove_filter"),
        "{default_candidates:?}"
    );
    assert_eq!(explicit_candidates.len(), 2, "{explicit_candidates:?}");
    assert!(
        explicit_candidates
            .iter()
            .all(|candidate| candidate.confidence == Confidence::Optimistic),
        "{explicit_candidates:?}"
    );

    let proven = candidates(
        "fn f(values: Vec<u8>, other: impl Iterator<Item = u8>) {
            values.iter().rev().take(1).skip(1).chain(values.iter()).zip(values.iter()).cloned().copied().by_ref().filter(keep).filter(keep);
            std::iter::empty::<u8>().filter(keep);
            std::iter::once(1u8).filter(keep);
            core::iter::empty::<u8>().filter(keep);
            core::iter::once(1u8).filter(keep);
            other.filter(keep);
        }",
        "@default",
    );
    assert_eq!(
        proven.iter().filter(|candidate| candidate.mutator == "iter.remove_filter").count(),
        7,
        "{proven:?}"
    );
}

#[test]
fn primitive_arithmetic_expressions_are_proven_in_default_selection() {
    let found = candidates(
        "fn sink<T>(_: T) {} fn f(a: i32, b: i32, x: f32, y: f32) { sink(a * b); sink(x / y); }",
        "@default",
    );
    let perturbations = found
        .iter()
        .filter(|candidate| matches!(candidate.mutator, "expr.increment" | "expr.decrement"))
        .collect::<Vec<_>>();

    assert_eq!(perturbations.len(), 4, "{found:?}");
    assert!(
        perturbations.iter().all(|candidate| candidate.confidence == Confidence::Proven),
        "{perturbations:?}"
    );
    assert!(
        perturbations.iter().any(|candidate| candidate.replacement.contains("1.0")),
        "{perturbations:?}"
    );
}

#[test]
fn primitive_methods_on_references_retain_numeric_evidence() {
    let source = "fn f(value: &f64) { consume(value.sqrt()); }";
    let found = candidates(source, "@default");
    let perturbations = found
        .iter()
        .filter(|candidate| matches!(candidate.mutator, "expr.increment" | "expr.decrement"))
        .collect::<Vec<_>>();

    assert_eq!(perturbations.len(), 2, "{found:?}");
    assert!(
        perturbations
            .iter()
            .all(|candidate| candidate.confidence == Confidence::Proven && candidate.replacement.contains("1.0")),
        "{perturbations:?}"
    );
}

#[test]
fn numeric_confidence_requires_resolved_field_ownership() {
    let source = "struct Record { count: usize } fn f(record: Record, mystery: Mystery) {
            consume(usize::from(1u8));
            consume(record.count);
            consume(mystery.value);
            let _ = (&mystery).value + 1;
        }";
    let found = candidates(source, "expr.increment,expr.decrement");
    let original = |candidate: &&Candidate| &source[candidate.span.clone()];
    let observed = |needle: &str| {
        let mut values = found
            .iter()
            .filter(|candidate| original(candidate) == needle)
            .map(|candidate| (candidate.span.clone(), candidate.mutator, candidate.confidence))
            .collect::<Vec<_>>();
        values.sort_by_key(|(span, mutator, _)| (span.start, span.end, *mutator));
        values
    };
    let expected = |needle: &str, confidence| {
        let mut values = source
            .match_indices(needle)
            .flat_map(|(start, matched)| {
                ["expr.increment", "expr.decrement"].map(move |mutator| (start..start + matched.len(), mutator, confidence))
            })
            .collect::<Vec<_>>();
        values.sort_by_key(|(span, mutator, _)| (span.start, span.end, *mutator));
        values
    };

    assert_eq!(observed("usize::from(1u8)"), expected("usize::from(1u8)", Confidence::Proven));
    assert_eq!(observed("record.count"), expected("record.count", Confidence::Optimistic));
    assert_eq!(observed("mystery.value"), expected("mystery.value", Confidence::Optimistic));
}

#[test]
fn signed_aliases_prove_zero_decrements() {
    let found = candidates(
        "type Signed = i32; fn returned() -> Signed { 0 } fn local() { let value: Signed = 0; consume(value); }",
        "@default",
    );
    let decrements = found
        .iter()
        .filter(|candidate| candidate.mutator == "literal.int_decrement" && candidate.replacement == "-1")
        .collect::<Vec<_>>();

    assert_eq!(decrements.len(), 2, "{found:?}");
    assert!(decrements.iter().all(|candidate| candidate.confidence == Confidence::Proven));
}

#[test]
fn inherited_primitive_aliases_ignore_later_type_shadows() {
    for target in ["Signed", "Chained", "Nested"] {
        let source = format!(
            "type Signed = i32; type Chained = Signed;
             fn f() {{ type i32 = u32; type Nested = Chained; let value: {target} = 0; consume(value); }}"
        );
        let found = candidates(&source, "@default");
        let decrements = found
            .iter()
            .filter(|candidate| candidate.mutator == "literal.int_decrement" && candidate.replacement == "-1")
            .collect::<Vec<_>>();
        assert_eq!(decrements.len(), 1, "{target}: {found:?}");
        assert_eq!(decrements[0].confidence, Confidence::Proven);
    }
    let found = candidates("type Generic<i32> = Option<i32>; fn f() -> Generic<bool> { None }", "fn_value.some");
    assert_eq!(
        found.iter().map(|candidate| candidate.replacement.as_str()).collect::<Vec<_>>(),
        ["Some(true)", "Some(false)"],
        "an alias's type parameter named like a primitive remains substitutable"
    );
}

#[test]
fn wildcard_imports_do_not_prove_primitive_signedness() {
    let source = "mod aliases; use aliases::*; fn f() -> i32 { 0 }";

    assert!(
        candidates(source, "@default")
            .iter()
            .all(|candidate| candidate.mutator != "literal.int_decrement"),
    );
    let explicit = candidates(source, "literal.int_decrement");
    assert_eq!(explicit.len(), 1, "{explicit:?}");
    assert_eq!(explicit[0].confidence, Confidence::Optimistic);
}

#[test]
fn local_generic_option_defaults_are_eligible() {
    let source = "#[derive(Default)] struct Option<T>(T); fn f(value: Option<u8>) { consume(value); }";
    let found = candidates(source, "parameter.default_shadow");

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(
        found[0].replacement,
        "{ let value: Option<u8> = Default::default(); consume(value); }"
    );
    assert_eq!(found[0].confidence, Confidence::Proven);
}

#[test]
fn imports_in_nested_modules_do_not_override_local_collection_declarations() {
    let source = "#[derive(Default)] struct Vec<T>(T);
        mod child { use std::vec::Vec; fn f() -> Vec<u8> { Vec::new() } }
        fn f() -> Vec<u8> { original() }";
    let found = candidates(source, "fn_value.empty_collection");
    let root = found.last().expect("the root function keeps its local Default replacement");

    assert_eq!(&source[root.span.clone()], "{ original() }");
    assert_eq!(root.replacement, "Default::default()");
    assert_eq!(root.confidence, Confidence::Proven);
}

#[test]
fn explicit_imports_do_not_borrow_unrelated_package_default_evidence() {
    let source = "mod local { struct Config; }
        use other_package::Config;
        fn f() -> Config { original() }";
    let found = candidates(source, "fn_value.default");

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn renamed_generic_imports_do_not_borrow_unrelated_package_evidence() {
    let source = "mod unused { struct Value; }
        mod selected { #[derive(Default)] pub struct Data<T>(pub T); }
        use selected::Data as Value;
        fn f() -> Value<bool> { original() }";
    let found = candidates(source, "fn_value.default");

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn typed_integer_ranges_preserve_iterator_evidence() {
    for source in [
        "fn f(range: core::ops::Range<u8>) -> usize { range.filter(|x| *x > 0).count() }",
        "fn f() -> usize { (0u8..4).filter(|x| *x > 0).count() }",
    ] {
        let found = candidates(source, "@default");
        assert!(
            found
                .iter()
                .any(|candidate| candidate.mutator == "iter.remove_filter" && candidate.confidence == Confidence::Proven),
            "{source}: {found:?}"
        );
    }
}

#[test]
fn shadowed_or_unsupported_range_types_remain_optimistic() {
    for source in [
        "struct Range<T>(T); fn f(range: Range<u8>) -> usize { range.filter(keep).count() }",
        "fn f(range: core::ops::Range<f32>) -> usize { range.filter(keep).count() }",
    ] {
        assert!(
            candidates(source, "@default")
                .iter()
                .all(|candidate| candidate.mutator != "iter.remove_filter"),
            "{source}"
        );
        let explicit = candidates(source, "iter.remove_filter");
        assert_eq!(explicit.len(), 1, "{source}: {explicit:?}");
        assert_eq!(explicit[0].confidence, Confidence::Optimistic);
    }
}

#[test]
fn named_array_lengths_do_not_prove_a_defaultable_length() {
    let source = "const LEN: usize = 2; fn f() -> [u8; LEN] { [1; LEN] }";
    let found = candidates(source, "fn_value.default");

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn renamed_self_imports_preserve_the_module_path() {
    let found = candidates(
        "use std::fmt::{self as formatting}; fn f() -> formatting::Result { original() }",
        "fn_value",
    );

    assert!(
        found.iter().any(|candidate| candidate.replacement == "Ok(Default::default())"),
        "{found:?}"
    );
}

#[test]
fn imported_collection_spellings_preserve_elements_without_guessing_a_default() {
    let found = candidates("use dependency::Thing as HashSet; fn f() -> HashSet<u8> { original() }", "fn_value");
    assert!(!found.is_empty(), "{found:?}");
    assert!(
        found.iter().all(|candidate| candidate.mutator != "fn_value.empty_collection"),
        "{found:?}"
    );
    assert!(
        found
            .iter()
            .filter(|candidate| candidate.mutator == "fn_value.one_element")
            .all(|candidate| candidate.confidence == Confidence::Optimistic),
        "{found:?}"
    );
}

#[test]
fn wildcard_imports_do_not_prove_bare_collection_apis() {
    let source = "use dependency::*; fn f(value: HashSet<u8>) { value.iter().filter(keep); }";

    assert!(
        candidates(source, "@default")
            .iter()
            .all(|candidate| candidate.mutator != "iter.remove_filter")
    );
    let explicit = candidates(source, "iter.remove_filter");
    assert_eq!(explicit.len(), 1, "{explicit:?}");
    assert_eq!(explicit[0].confidence, Confidence::Optimistic);
}

#[test]
fn shadowed_result_and_string_replacements_remain_optimistic() {
    for source in [
        "struct Result<T, E>(T, E); fn f() -> Result<u8, u8> { original() }",
        "struct String; fn f() -> String { original() }",
    ] {
        let found = candidates(source, "fn_value");

        assert!(!found.is_empty(), "{source}: {found:?}");
        assert!(
            found.iter().all(|candidate| candidate.confidence == Confidence::Optimistic),
            "{source}: {found:?}"
        );
    }
}

#[test]
fn cross_kind_collection_imports_remain_optimistic() {
    let source = "use std::collections::HashMap as Vec; fn f() -> Vec<bool, bool> { original() }";
    let found = candidates(source, "fn_value");
    let one_element = found
        .iter()
        .find(|candidate| candidate.mutator == "fn_value.one_element")
        .expect("the unresolved collection shape remains available explicitly");

    assert_eq!(one_element.confidence, Confidence::Optimistic);
}

#[test]
fn same_named_dependency_collections_remain_optimistic() {
    let source = "use dependency::HashSet; fn f(value: HashSet<u8>) -> HashSet<u8> {
        value.iter().filter(keep); original()
    }";

    assert!(
        candidates(source, "@default")
            .iter()
            .all(|candidate| candidate.mutator != "iter.remove_filter"),
    );
    let explicit = candidates(source, "iter.remove_filter,fn_value");
    assert!(
        explicit
            .iter()
            .filter(|candidate| matches!(candidate.mutator, "iter.remove_filter" | "fn_value.one_element"))
            .all(|candidate| candidate.confidence == Confidence::Optimistic),
        "{explicit:?}"
    );
}

#[test]
fn dependency_collection_aliases_do_not_supply_default_evidence() {
    let source = "type Alias<T> = dependency::HashSet<T>; fn f() -> Alias<u8> { original() }";
    let found = candidates(source, "fn_value");

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn bounded_payloads_prove_defaults_for_local_generic_collections() {
    let source = "#[derive(Default)] struct Vec<T>(T);
        fn f<T: Default>() -> Vec<T> { original() }";
    let found = candidates(source, "fn_value.empty_collection");

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].replacement, "Default::default()");
    assert_eq!(found[0].confidence, Confidence::Proven);
}

#[test]
fn directly_qualified_dependency_collections_do_not_prove_iterator_methods() {
    let source = "fn f(value: dependency::Vec<u8>) { value.iter().filter(keep); }";

    assert!(
        candidates(source, "@default")
            .iter()
            .all(|candidate| candidate.mutator != "iter.remove_filter")
    );
    let explicit = candidates(source, "iter.remove_filter");
    assert_eq!(explicit.len(), 1, "{explicit:?}");
    assert_eq!(explicit[0].confidence, Confidence::Optimistic);
}

#[test]
fn attributed_calls_do_not_offer_default_replacements() {
    let source = "fn local() -> usize { 1 } fn f() -> usize { #[allow(unused)] local() }";
    let found = candidates(source, "call.replace_with_default,call_result.default");

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn imported_collection_aliases_with_known_default_use_the_trait_constructor() {
    let source = "
        use rustc_hash::FxHashSet as HashSet;
        fn f() -> HashSet<u8> { original() }
    ";
    let found = candidates(source, "fn_value.empty_collection");

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].replacement, "Default::default()");
    assert_eq!(found[0].confidence, Confidence::Proven);
}

#[test]
fn custom_typed_iterator_roots_remain_optimistic() {
    let source = "fn f(value: Input) { value.iter().filter(keep); }";

    assert!(
        candidates(source, "@default")
            .iter()
            .all(|candidate| candidate.mutator != "iter.remove_filter")
    );
    let explicit = candidates(source, "iter.remove_filter");
    assert_eq!(explicit.len(), 1, "{explicit:?}");
    assert_eq!(explicit[0].confidence, Confidence::Optimistic);
}

#[test]
fn primitive_extension_methods_do_not_borrow_numeric_return_evidence() {
    for source in [
        "trait Count { fn count(&self) -> bool; }
         impl Count for u8 { fn count(&self) -> bool { true } }
         fn f(n: u8) { consume(n.count()); }",
        "trait Power { fn pow(&self) -> bool; }
         impl Power for f32 { fn pow(&self) -> bool { true } }
         fn f(n: f32) { consume(n.pow()); }",
    ] {
        assert!(
            candidates(source, "@default")
                .iter()
                .all(|candidate| !matches!(candidate.mutator, "expr.increment" | "expr.decrement"))
        );
        let explicit = candidates(source, "expr.increment,expr.decrement");
        assert_eq!(explicit.len(), 2, "{source}: {explicit:?}");
        assert!(explicit.iter().all(|candidate| candidate.confidence == Confidence::Optimistic));
    }
}

#[test]
fn collection_extension_methods_do_not_borrow_numeric_return_evidence() {
    let source = "trait Absolute { fn abs(&self) -> bool; }
        impl Absolute for Vec<u8> { fn abs(&self) -> bool { true } }
        fn f(values: Vec<u8>) { consume(values.abs()); }";

    assert!(
        candidates(source, "@default")
            .iter()
            .all(|candidate| !matches!(candidate.mutator, "expr.increment" | "expr.decrement"))
    );
    let explicit = candidates(source, "expr.increment,expr.decrement");
    assert_eq!(explicit.len(), 2, "{explicit:?}");
    assert!(explicit.iter().all(|candidate| candidate.confidence == Confidence::Optimistic));
}

#[test]
fn custom_impl_iterator_traits_remain_optimistic() {
    let source = "fn f(value: impl dependency::Iterator) { value.filter(keep); }";

    assert!(
        candidates(source, "@default")
            .iter()
            .all(|candidate| candidate.mutator != "iter.remove_filter")
    );
    let explicit = candidates(source, "iter.remove_filter");
    assert_eq!(explicit.len(), 1, "{explicit:?}");
    assert_eq!(explicit[0].confidence, Confidence::Optimistic);
}

#[test]
fn imported_collection_spellings_do_not_prove_iterator_roots() {
    let source = "use dependency::Thing as Vec; fn f(value: Vec<u8>) { value.iter().filter(keep); }";

    assert!(
        candidates(source, "@default")
            .iter()
            .all(|candidate| candidate.mutator != "iter.remove_filter")
    );
    let explicit = candidates(source, "iter.remove_filter");
    assert_eq!(explicit.len(), 1, "{explicit:?}");
    assert_eq!(explicit[0].confidence, Confidence::Optimistic);
}

#[test]
fn renamed_standard_iterator_constructors_are_proven() {
    let source = "use std::iter::once as singleton; fn f() { singleton(1).filter(keep); }";
    let found = candidates(source, "@default");

    assert!(
        found
            .iter()
            .any(|candidate| candidate.mutator == "iter.remove_filter" && candidate.confidence == Confidence::Proven),
        "{found:?}"
    );
}

#[test]
fn parenthesized_iterator_receivers_are_proven() {
    let found = candidates("fn f() { (0..4).filter(keep); }", "@default");

    assert!(
        found
            .iter()
            .any(|candidate| candidate.mutator == "iter.remove_filter" && candidate.confidence == Confidence::Proven),
        "{found:?}"
    );
}

#[test]
fn unresolved_range_receivers_remain_optimistic() {
    let source = "fn f(a: External, b: External) { (a..b).filter(keep); }";

    assert!(
        candidates(source, "@default")
            .iter()
            .all(|candidate| candidate.mutator != "iter.remove_filter")
    );
    let explicit = candidates(source, "iter.remove_filter");
    assert_eq!(explicit.len(), 1, "{explicit:?}");
    assert_eq!(explicit[0].confidence, Confidence::Optimistic);
}

#[test]
fn upper_bound_only_ranges_remain_optimistic() {
    for source in ["fn f() { (..4).filter(keep); }", "fn f() { (..=4).filter(keep); }"] {
        assert!(
            candidates(source, "@default")
                .iter()
                .all(|candidate| candidate.mutator != "iter.remove_filter"),
            "{source}"
        );
        let explicit = candidates(source, "iter.remove_filter");
        assert_eq!(explicit.len(), 1, "{source}: {explicit:?}");
        assert_eq!(explicit[0].confidence, Confidence::Optimistic);
    }
}

#[test]
fn standard_iterator_adapters_preserve_proven_receivers() {
    for adapter in [
        "scan(0, scan)",
        "step_by(2)",
        "take_while(keep)",
        "skip_while(keep)",
        "map_while(map)",
        "cycle()",
    ] {
        let source = format!("fn f() {{ (0..4).{adapter}.filter(keep); }}");
        let found = candidates(&source, "@default");
        assert!(
            found
                .iter()
                .any(|candidate| candidate.mutator == "iter.remove_filter" && candidate.confidence == Confidence::Proven),
            "{adapter}: {found:?}"
        );
    }
}

#[test]
fn overloaded_arithmetic_and_negation_remain_optimistic() {
    for source in [
        "fn f(value: Input, amount: i32) { consume(value + amount); }",
        "fn f(value: Input) { consume(-value); }",
    ] {
        assert!(
            candidates(source, "@default")
                .iter()
                .all(|candidate| !matches!(candidate.mutator, "expr.increment" | "expr.decrement")),
            "{source}"
        );
        let explicit = candidates(source, "expr.increment,expr.decrement");
        assert!(!explicit.is_empty(), "{source}");
        assert!(
            explicit.iter().all(|candidate| candidate.confidence == Confidence::Optimistic),
            "{source}: {explicit:?}"
        );
    }
}

#[test]
fn unresolved_fields_iterator_extrema_and_fallible_numeric_calls_remain_optimistic() {
    for (source, target) in [
        (
            "struct Local { count: usize } fn f(external: dependency::Record) { consume(external.count); }",
            "external.count",
        ),
        ("fn f(values: Vec<u8>) { consume(values.iter().max()); }", "values.iter().max()"),
        ("fn f(value: u8) { consume(u32::try_from(value)); }", "u32::try_from(value)"),
    ] {
        assert!(
            candidates(source, "@default")
                .iter()
                .filter(|candidate| &source[candidate.span.clone()] == target)
                .all(|candidate| !matches!(candidate.mutator, "expr.increment" | "expr.decrement")),
            "{source}"
        );
        let explicit = candidates(source, "expr.increment,expr.decrement")
            .into_iter()
            .filter(|candidate| &source[candidate.span.clone()] == target)
            .collect::<Vec<_>>();
        assert!(!explicit.is_empty(), "{source}");
        assert!(
            explicit.iter().all(|candidate| candidate.confidence == Confidence::Optimistic),
            "{source}: {explicit:?}"
        );
    }
}

#[test]
fn custom_collection_parameters_require_positive_default_evidence() {
    for ty in [
        "std::collections::HashSet<u8, CustomBuildHasher>",
        "std::collections::HashMap<u8, u8, CustomBuildHasher>",
    ] {
        let source = format!("fn f() -> {ty} {{ original() }}");
        let found = candidates(&source, "fn_value.empty_collection");

        assert!(found.is_empty(), "{source}: {found:?}");
    }
}

#[test]
fn floating_point_ranges_do_not_prove_iterator_adapters() {
    for source in [
        "fn f() { (0.0..1.0).filter(keep); }",
        "fn f(start: f32, end: f32) { (start..end).filter(keep); }",
    ] {
        assert!(
            candidates(source, "@default")
                .iter()
                .all(|candidate| candidate.mutator != "iter.remove_filter"),
            "{source}"
        );
        let explicit = candidates(source, "iter.remove_filter");
        assert_eq!(explicit.len(), 1, "{source}: {explicit:?}");
        assert_eq!(explicit[0].confidence, Confidence::Optimistic);
    }
}

#[test]
fn unknown_array_elements_do_not_supply_default_evidence_under_any_selection() {
    let source = "fn f() -> [dependency::Value; 1] { original() }";

    let defaults = candidates(source, "@default");
    assert!(defaults.is_empty(), "{defaults:?}");
    let explicit = candidates(source, "fn_value.default");
    assert!(explicit.is_empty(), "{explicit:?}");
}

#[test]
fn arrays_of_promotable_references_have_proven_defaults() {
    for source in [
        "fn f() -> [&'static str; 1] { original() }",
        "fn f() -> [&'static [u8]; 1] { original() }",
        "fn f() -> [[&'static str; 1]; 1] { original() }",
    ] {
        for selection in ["@default", "fn_value.default"] {
            let found = candidates(source, selection);
            assert_eq!(found.len(), 1, "{source} with {selection}: {found:?}");
            assert_eq!(found[0].mutator, "fn_value.default");
            assert_eq!(found[0].replacement, "Default::default()");
            assert_eq!(found[0].confidence, Confidence::Proven);
        }
    }
}

#[test]
fn arrays_of_string_references_require_trusted_primitive_identity() {
    for root in ["core", "std"] {
        let declaration = format!("mod {root} {{ pub mod primitive {{ pub struct str; }} }}");
        for (path, trusted) in [
            (format!("::{root}::primitive::str"), true),
            (format!("{root}::primitive::str"), false),
        ] {
            for length in [0, 1] {
                let source = format!("{declaration} fn f() -> [&'static {path}; {length}] {{ loop {{}} }}");
                for selection in ["@default", "fn_value.default"] {
                    let found = candidates(&source, selection);
                    assert_eq!(found.len(), usize::from(trusted || length == 0), "{source}: {found:?}");
                    assert!(
                        found.iter().all(|candidate| candidate.confidence == Confidence::Proven),
                        "{source}: {found:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn shadowed_option_replacements_remain_optimistic() {
    let source = "struct Option<T>(T); fn f() -> Option<u8> { Option(1) }";
    let found = candidates(source, "fn_value");
    let option_values = found
        .iter()
        .filter(|candidate| matches!(candidate.mutator, "fn_value.none" | "fn_value.some" | "fn_value.some_default"))
        .collect::<Vec<_>>();

    assert!(!option_values.is_empty(), "{found:?}");
    assert!(
        option_values.iter().all(|candidate| candidate.confidence == Confidence::Optimistic),
        "{found:?}"
    );
}

#[test]
fn incomplete_default_indexes_do_not_prove_local_default_implementations() {
    let file = SourceFile::parse("test.rs", "struct Config; fn f() -> Config { original() }".to_owned()).unwrap();
    let found = collect(&file, &Selection::parse("fn_value.default").unwrap());

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn custom_numeric_method_spellings_remain_optimistic() {
    let source = "fn f(value: Input) { consume(value.len()); }";

    assert!(
        candidates(source, "@default")
            .iter()
            .all(|candidate| !matches!(candidate.mutator, "expr.increment" | "expr.decrement"))
    );
    let explicit = candidates(source, "expr.increment,expr.decrement");
    assert_eq!(explicit.len(), 2, "{explicit:?}");
    assert!(explicit.iter().all(|candidate| candidate.confidence == Confidence::Optimistic));
}

#[test]
fn qualified_constants_do_not_borrow_local_numeric_evidence() {
    let source = "const LIMIT: usize = 1; fn f() { consume(dependency::LIMIT); }";

    assert!(
        candidates(source, "@default")
            .iter()
            .all(|candidate| !matches!(candidate.mutator, "expr.increment" | "expr.decrement"))
    );
    assert!(candidates(source, "expr.increment,expr.decrement").is_empty());
}

#[test]
fn signed_comparisons_and_assignments_prove_zero_decrements() {
    for source in [
        "fn f(n: i32) -> bool { n < 0 }",
        "fn f(n: i32) -> bool { 0 < n }",
        "fn f(a: i32, b: i32) -> bool { (a + b) < 0 }",
        "fn f(mut n: i32) { n = 0; consume(n); }",
    ] {
        let found = candidates(source, "@default");
        assert!(
            found.iter().any(|candidate| {
                candidate.mutator == "literal.int_decrement" && candidate.replacement == "-1" && candidate.confidence == Confidence::Proven
            }),
            "{source}: {found:?}"
        );
    }
}

#[test]
fn expression_perturbations_use_a_float_unit_when_the_type_is_written() {
    for source in [
        "fn f(value: f64) { consume(value); }",
        "fn f(value: f32) -> f32 { value }",
        "fn f(value: f64) -> f64 { return value; }",
        "fn f(value: usize) { consume(value as f64); }",
        "fn f(value: std::time::Duration) { consume(value.as_secs_f64()); }",
    ] {
        let found = candidates(source, "expr.increment,expr.decrement");
        let replacements = found.iter().map(|candidate| candidate.replacement.as_str()).collect::<Vec<_>>();

        assert!(
            replacements.iter().any(|replacement| replacement.ends_with("+ 1.0")),
            "{source}: {found:?}"
        );
        assert!(
            replacements.iter().any(|replacement| replacement.ends_with("- 1.0")),
            "{source}: {found:?}"
        );
        assert!(
            replacements
                .iter()
                .all(|replacement| !replacement.ends_with("+ 1") && !replacement.ends_with("- 1"))
        );
    }
}

#[test]
fn float_named_methods_on_unresolved_receivers_are_not_assumed_numeric() {
    let source = "trait Clock { fn as_secs_f64(&self) -> f64; } fn f(value: impl Clock) { consume(value.as_secs_f64()); }";
    let found = candidates(source, "expr.increment,expr.decrement");

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn inferred_local_types_override_file_wide_numeric_name_evidence() {
    let source = "
        fn text_newline() -> &'static str { \"\\n\" }
        fn writes() {
            let newline = text_newline();
            consume(newline);
        }
        fn numeric(newline: usize) {
            consume(newline + 1);
        }
    ";
    let found = candidates(source, "expr.increment,expr.decrement");

    assert!(
        found
            .iter()
            .all(|candidate| !candidate.replacement.contains("(newline)") || candidate.item_path.as_ref() == "numeric"),
        "{found:?}"
    );
}

#[test]
fn qualified_calls_do_not_consume_bare_local_return_signatures() {
    let source = "
        fn value() -> String { String::new() }
        fn f() -> i32 { external::value() }
    ";
    let found = candidates(source, "expr.increment,expr.decrement");

    assert!(
        found.iter().any(|candidate| candidate.replacement == "(external::value()) + 1"),
        "{found:?}"
    );
    assert!(
        found.iter().any(|candidate| candidate.replacement == "(external::value()) - 1"),
        "{found:?}"
    );
}

#[test]
fn collector_inference_classes_keep_their_positive_and_shadow_boundaries() {
    struct Case {
        source: &'static str,
        mutators: &'static str,
        forbidden: &'static str,
        expected_control: Option<&'static str>,
    }

    let cases = [
        Case {
            source: "fn f(mut value: Option<String>) { value.as_mut().filter(|value| !value.is_empty()); }",
            mutators: "iter.remove_filter",
            forbidden: "filter",
            expected_control: None,
        },
        Case {
            source: "fn f(name: &str) { std::env::var(name).ok().filter(|value| !value.is_empty()); }",
            mutators: "iter.remove_filter",
            forbidden: "filter",
            expected_control: None,
        },
        Case {
            source: "use chrono::DateTime; fn f() { let value = DateTime::from_timestamp(0, 0); consume(value + 1); }",
            mutators: "expr.increment,expr.decrement",
            forbidden: "(value)",
            expected_control: None,
        },
        Case {
            source: "use chrono::NaiveDateTime; fn f() { let value = NaiveDateTime::from_timestamp_opt(0, 0); consume(value + 1); }",
            mutators: "expr.increment,expr.decrement",
            forbidden: "(value)",
            expected_control: None,
        },
        Case {
            source: "use std::time::Instant; fn f() { let value = Instant::now(); consume(value + 1); }",
            mutators: "expr.increment,expr.decrement",
            forbidden: "(value)",
            expected_control: None,
        },
        Case {
            source: "use core::time::Duration; fn f() { let value = Duration::from_secs(1); consume(value + 1); }",
            mutators: "expr.increment,expr.decrement",
            forbidden: "(value)",
            expected_control: None,
        },
        Case {
            source: "struct Cell; impl Cell { fn as_mut(&mut self) -> usize { 0 } fn filter(self, _: impl Fn(usize) -> bool) {} } fn f(mut value: Cell) { value.as_mut(); value.filter(|_| true); }",
            mutators: "iter.remove_filter",
            forbidden: "unreachable",
            expected_control: Some("value"),
        },
        Case {
            source: "mod env { pub fn var(_: &str) -> usize { 0 } } fn f() -> usize { env::var(\"X\") }",
            mutators: "expr.increment,expr.decrement",
            forbidden: "unreachable",
            expected_control: Some("(env::var(\"X\")) + 1"),
        },
        Case {
            source: "struct DateTime; impl DateTime { fn now() -> usize { 0 } } fn f() -> usize { DateTime::now() }",
            mutators: "expr.increment,expr.decrement",
            forbidden: "unreachable",
            expected_control: Some("(DateTime::now()) + 1"),
        },
        Case {
            source: "struct Duration; impl Duration { fn from_secs(_: usize) -> usize { 0 } } fn f() -> usize { Duration::from_secs(1) }",
            mutators: "expr.increment,expr.decrement",
            forbidden: "unreachable",
            expected_control: Some("(Duration::from_secs(1)) + 1"),
        },
    ];

    for case in cases {
        let found = candidates(case.source, case.mutators);
        assert!(
            found.iter().all(|candidate| !candidate.replacement.contains(case.forbidden)),
            "{}: {found:?}",
            case.source
        );
        if let Some(expected) = case.expected_control {
            assert!(
                found.iter().any(|candidate| candidate.replacement.contains(expected)),
                "{}: {found:?}",
                case.source
            );
        }
    }
}

#[test]
fn an_inferred_unsigned_index_marks_its_zero_initializer() {
    let source = "fn f(bytes: &[u8]) { let mut cursor = 0; consume(&bytes[cursor..]); cursor += 1; }";
    let found = candidates(source, "literal.int_decrement");

    assert!(found.iter().all(|candidate| candidate.replacement != "-1"), "{found:?}");
}

#[test]
fn option_producing_chains_do_not_offer_iterator_filter_removal() {
    for source in [
        "fn f(name: &str) -> Option<std::ffi::OsString> { std::env::var_os(name).filter(|value| !value.is_empty()) }",
        "fn f(value: Option<String>) -> Option<&String> { value.as_ref().filter(|value| !value.is_empty()) }",
        "fn read() -> Result<String, ()> { todo!() } fn f() -> Option<String> { read().ok().filter(|value| !value.is_empty()) }",
    ] {
        let found = candidates(source, "iter.remove_filter");

        assert!(found.is_empty(), "{source}: {found:?}");
    }
}

#[test]
fn an_inferred_float_local_uses_float_perturbation_units() {
    let source = "fn ratio() -> f64 { 0.5 } fn f() { let value = ratio(); consume(value); }";
    let found = candidates(source, "expr.increment,expr.decrement");
    let replacements = found.iter().map(|candidate| candidate.replacement.as_str()).collect::<Vec<_>>();

    assert!(replacements.contains(&"(value) + 1.0"), "{found:?}");
    assert!(replacements.contains(&"(value) - 1.0"), "{found:?}");
}

#[test]
fn a_generic_local_collection_shadow_uses_its_proven_default() {
    let source = "#[derive(Default)] struct Vec<T>(std::marker::PhantomData<T>); fn f() -> Vec<u8> { make() }";
    let found = candidates(source, "fn_value.empty_collection");

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].replacement, "Default::default()");
}

#[test]
fn a_generic_local_collection_shadow_without_satisfied_default_bounds_has_no_empty_constructor() {
    let source = "
        struct NoDefault;
        #[derive(Default)]
        struct Vec<T>(T);
        fn f() -> Vec<NoDefault> { make() }
    ";
    let found = candidates(source, "fn_value.empty_collection");

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn nested_return_scopes_do_not_inherit_an_unsigned_function_context() {
    for source in [
        "fn f() -> u32 { let nested = || -> i32 { return 0; }; nested() as u32 }",
        "fn f() -> u32 { let nested = async { return 0; }; drop(nested); return 0; }",
    ] {
        let found = candidates(source, "literal.int_decrement");

        assert_eq!(
            found.iter().filter(|candidate| candidate.replacement == "-1").count(),
            1,
            "{source}: {found:?}"
        );
    }
}

#[test]
fn an_explicitly_unsigned_closure_has_its_own_return_context() {
    let source = "fn f() -> i32 { let nested = || -> u32 { return 0; }; nested() as i32 }";
    let found = candidates(source, "literal.int_decrement");

    assert!(found.iter().all(|candidate| candidate.replacement != "-1"), "{source}: {found:?}");
}

#[test]
fn nested_nonnumeric_returns_do_not_inherit_a_numeric_function_context() {
    for source in [
        "fn f() -> i32 { let nested = || -> String { return make_string(); }; drop(nested); 1 }",
        "fn f() -> i32 { let nested = || { return make_string(); }; drop(nested); 1 }",
        "fn f() -> i32 { let nested = async { return make_string(); }; drop(nested); 1 }",
    ] {
        let found = mutators(source, "expr.increment,expr.decrement");

        assert!(found.is_empty(), "{source}: {found:?}");
    }
}

#[test]
fn an_explicitly_typed_closure_uses_its_own_error_context() {
    let source = "use std::io; fn f() -> Result<u8, io::Error> { let nested = || -> Result<u8, crate::Error> { Ok(1) }; nested() }";
    let found = mutators(source, "result.ok_to_err");

    assert!(found.is_empty(), "{source}: {found:?}");
}

#[test]
fn unknown_nested_error_contexts_are_conservative() {
    for source in [
        "use std::io; fn f() -> Result<u8, io::Error> { let nested = || { Ok(1) }; nested() }",
        "use std::io; fn f() -> Result<u8, io::Error> { let nested = async { Ok(1) }; block_on(nested) }",
    ] {
        let found = mutators(source, "result.ok_to_err");

        assert!(found.is_empty(), "{source}: {found:?}");
    }
}

#[test]
fn a_borrowed_literal_array_is_left_alone_so_it_can_still_be_promoted() {
    let source = "fn f(k: &str) -> Option<&'static [&'static str]> { Some(match k { \"a\" => &[\"id\", \"name\"], _ => return None }) }";
    let found = mutators(source, "literal");

    assert!(found.is_empty(), "promotable borrow was instrumented: {found:?}");
}

#[test]
fn a_borrowed_array_of_computed_values_is_still_mutated() {
    let found = mutators("fn f(n: i32) -> i32 { let v = &[n + 1, n * 2]; v[0] }", "arith");

    assert!(found.contains(&"arith.add_to_sub"));
}

#[test]
fn a_let_chain_condition_is_not_negated_or_replaced() {
    let source = "fn f(x: Option<i32>, y: bool) -> i32 { if let Some(n) = x && y { n } else { 0 } }";
    let found = mutators(source, "cond,logical");

    assert!(found.is_empty(), "let-chain condition was mutated: {found:?}");
}

#[test]
fn a_binding_at_the_end_of_a_let_chain_is_also_recognized() {
    let source = "fn f(x: Option<i32>, y: bool) -> i32 { if y && let Some(n) = x { n } else { 0 } }";
    let found = mutators(source, "cond,logical");

    assert!(found.is_empty(), "trailing let-chain binding was mutated: {found:?}");
}

#[test]
fn a_while_let_chain_condition_is_not_negated() {
    let source = "fn f(mut x: Option<i32>, y: bool) -> i32 { while let Some(_n) = x && y { x = None; } 0 }";
    let found = mutators(source, "cond");

    assert!(!found.contains(&"cond.negate"));
}

#[test]
fn an_ordinary_compound_condition_is_still_mutated() {
    let found = mutators(
        "fn f(a: bool, b: bool) -> bool { if a && b { true } else { false } }",
        "cond,logical",
    );

    assert!(found.contains(&"cond.negate"));
    assert!(found.contains(&"logical.and_to_or"));
}

#[test]
fn an_empty_string_literal_is_not_replaced_by_an_empty_string() {
    let found = mutators("fn f() -> &'static str { \"\" }", "literal");

    assert!(!found.contains(&"literal.str_to_empty"));
    assert!(found.contains(&"literal.str_to_xyzzy"));
}

#[test]
fn the_marker_string_is_not_replaced_by_itself() {
    // The mutant would be the original program, so it could never be killed and would be
    // reported as a survivor on every run.
    let found = mutators("fn f() -> &'static str { \"xyzzy\" }", "literal");

    assert!(!found.contains(&"literal.str_to_xyzzy"), "{found:?}");
    assert!(found.contains(&"literal.str_to_empty"), "{found:?}");
}

#[test]
fn a_panic_message_is_not_rewritten() {
    let found = mutators("fn f(x: Option<i32>) -> i32 { x.expect(\"x must be present\") }", "literal");

    assert!(!found.contains(&"literal.str_to_empty"), "{found:?}");
    assert!(!found.contains(&"literal.str_to_xyzzy"), "{found:?}");
}

#[test]
fn an_expected_error_message_is_not_rewritten() {
    let found = mutators("fn f(x: Result<i32, String>) -> String { x.expect_err(\"must fail\") }", "literal");

    assert!(!found.contains(&"literal.str_to_xyzzy"), "{found:?}");
}

#[test]
fn a_value_a_panic_message_is_asked_of_is_still_mutated() {
    // Only the message is exempt. The receiver is ordinary code and stays in the population.
    let found = mutators(
        "fn f(x: &str) -> i32 { x.strip_prefix(\"go\").expect(\"prefixed\").len() as i32 }",
        "literal",
    );

    assert!(found.contains(&"literal.str_to_xyzzy"), "{found:?}");
}

#[test]
fn a_call_that_merely_shares_the_name_keeps_its_arguments() {
    // `expect` with any other arity is somebody else's method, not the standard library's.
    let found = mutators(
        "struct S; impl S { fn expect(&self, _a: &str, _b: &str) {} } fn f(s: S) { s.expect(\"one\", \"two\") }",
        "literal",
    );

    assert!(found.contains(&"literal.str_to_xyzzy"), "{found:?}");
}

#[test]
fn a_condition_that_is_already_a_literal_is_not_replaced_by_that_literal() {
    let found = mutators("fn f() -> i32 { if true { 1 } else { 2 } }", "cond");

    assert!(!found.contains(&"cond.always_true"), "{found:?}");
    assert!(found.contains(&"cond.always_false"), "{found:?}");

    let found = mutators("fn f() -> i32 { if false { 1 } else { 2 } }", "cond");

    assert!(found.contains(&"cond.always_true"), "{found:?}");
    assert!(!found.contains(&"cond.always_false"), "{found:?}");
}

#[test]
fn negated_integer_zero_has_no_mutant_but_negative_float_zero_does() {
    assert!(candidates("fn f() -> i32 { -0 }", "unary.remove_neg").is_empty());
    assert!(!candidates("fn f() -> f64 { -0.0 }", "unary.remove_neg").is_empty());
    assert!(!candidates("fn f() -> i32 { -1 }", "unary.remove_neg").is_empty());
}

#[test]
fn a_parenthesised_zero_is_still_recognised_under_negation() {
    // `-(0)` is exactly as much its own negation as `-0` is; a reader would not expect the
    // redundant parentheses to turn a no-op mutant into a real one.
    assert!(candidates("fn f() -> i32 { -(0) }", "unary.remove_neg").is_empty());
}

#[test]
fn associated_const_initializers_are_not_mutated() {
    // A guard cannot be called in a const-evaluation context, so the mutant would not compile.
    let source = "struct S; impl S { const N: i32 = 1 + 2; }";

    assert!(candidates(source, "").is_empty(), "{:?}", candidates(source, ""));
}

#[test]
fn trait_const_defaults_are_not_mutated() {
    let source = "trait T { const N: i32 = 1 + 2; }";

    assert!(candidates(source, "").is_empty(), "{:?}", candidates(source, ""));
}

#[test]
fn a_string_returning_function_gets_an_owned_marker() {
    // `"xyzzy"` is a `&'static str`, so a `String`-returning function needs the owned form or
    // every one of these mutants is withdrawn as unviable.
    let found = candidates("fn f() -> String { String::new() }", "fn_value.xyzzy_string");

    assert_eq!(found[0].replacement, "\"xyzzy\".to_owned()");
}

#[test]
fn booleans_flip_to_the_other_value() {
    let found = candidates("fn f() -> bool { true }", "literal.bool_flip");

    assert_eq!(found[0].replacement, "false");
}

#[test]
fn compound_assignment_is_mutated() {
    let found = mutators("fn f(a: &mut i32) { *a += 1; }", "assign");

    assert_eq!(found, vec!["assign.add_to_sub"]);
}

#[test]
fn unit_increments_keep_subtraction_but_skip_multiplication() {
    for right in ["1", "1u32", "1_u32", "01", "0b1", "0o1", "0x1u32", "((1))"] {
        let source = format!("fn f(a: &mut u32) {{ *a += {right}; }}");
        for selection in ["assign", "@default", "assign.add_to_mul,assign.add_to_sub"] {
            let found = candidates(&source, selection)
                .into_iter()
                .filter(|candidate| candidate.mutator.starts_with("assign."))
                .map(|candidate| (candidate.mutator, candidate.replacement.to_string()))
                .collect::<Vec<_>>();

            assert_eq!(found, [("assign.add_to_sub", format!("*a -= ({right})"))], "{source}: {selection}");
        }
    }
}

#[test]
fn other_increment_operands_keep_multiplication_candidates() {
    for right in ["0", "2", "-1", "amount", "STEP", "step()", "1 + 0", "{ 1 }", "1 as i32"] {
        let source = format!(
            "const STEP: i32 = 1; fn step() -> i32 {{ 1 }}
             fn f(a: &mut i32, amount: i32) {{ *a += {right}; }}"
        );
        let found = candidates(&source, "assign.add_to_mul")
            .into_iter()
            .map(|candidate| candidate.replacement.to_string())
            .collect::<Vec<_>>();

        assert_eq!(found, [format!("*a *= ({right})")], "{source}");
    }

    let found = candidates("fn f(a: &mut f64) { *a += 1.0; }", "assign.add_to_mul");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].replacement, "*a *= (1.0)");
}

#[test]
fn unary_operators_can_be_removed() {
    let found = mutators("fn f(a: i32) -> i32 { -a }", "unary");

    assert_eq!(found, vec!["unary.remove_neg"]);
}

#[test]
fn logical_not_can_be_removed() {
    let found = candidates("fn f(a: bool) -> bool { !a }", "unary.remove_not");

    assert_eq!(found[0].replacement, "a");
}

#[test]
fn statement_deletion_covers_calls_assignments_and_ignored_statements() {
    let source = "fn f(v: &mut Vec<i32>, mut a: i32) {
        v.push(1);
        a = 2;
        a += 3;
        a + 4;
    }";
    let found = mutators(source, "stmt");

    assert!(found.contains(&"stmt.delete_call"));
    assert_eq!(found.iter().filter(|name| **name == "stmt.delete_assign").count(), 2);
}

/// A `let` with no value makes the assignment that settles it load-bearing, and deleting it
/// produces a mutant that cannot compile. The error rustc raises, E0381, is reported at the
/// binding's first *use* rather than at the deleted statement, so withdrawal cannot match the
/// diagnostic to the mutant that caused it and abandons the entire run. The assignment must
/// therefore never become a candidate in the first place.
#[test]
fn the_assignment_settling_a_deferred_let_is_not_deletable() {
    let source = "fn f(flag: bool) -> i32 {
        let scanned;
        if flag {
            scanned = 1;
        } else {
            scanned = 2;
        }
        scanned
    }";
    let found = mutators(source, "stmt.delete_assign");

    assert!(found.is_empty(), "{found:?}");
}

/// The exemption is about the binding being empty, not about the name. A `let` that supplies a
/// value leaves its later assignments as ordinary overwrites, which a test that reads the
/// variable afterwards should notice going missing.
#[test]
fn assigning_to_an_initialised_binding_stays_deletable() {
    let source = "fn f() -> i32 {
        let mut scanned = 0;
        scanned = 1;
        scanned
    }";
    let found = mutators(source, "stmt.delete_assign");

    assert_eq!(found, vec!["stmt.delete_assign"]);
}

/// Shadowing re-uses the name for a different binding, and the new one is initialised. Because
/// declarations are recorded in source order, the second `let` must lift the exemption the
/// first one installed rather than leaving the name exempt for the rest of the function.
#[test]
fn a_later_initialised_let_lifts_the_deferral_for_that_name() {
    let source = "fn f() -> i32 {
        let scanned;
        scanned = 1;
        let mut scanned = scanned;
        scanned = 2;
        scanned
    }";
    let found = mutators(source, "stmt.delete_assign");

    assert_eq!(found, vec!["stmt.delete_assign"]);
}

/// Deferred names are per-function: a nested function cannot see the outer one's locals, so an
/// assignment to its own fully-initialised binding must not inherit the outer exemption.
#[test]
fn a_nested_function_does_not_inherit_deferred_names() {
    let source = "fn outer() -> i32 {
        let scanned;
        scanned = 1;
        fn inner() -> i32 {
            let mut scanned = 0;
            scanned = 5;
            scanned
        }
        scanned + inner()
    }";
    let found = mutators(source, "stmt.delete_assign");

    assert_eq!(found, vec!["stmt.delete_assign"]);
}

/// The exemption is keyed on a bare name because only a bare name can be what a deferred `let`
/// is waiting on. Assigning through a field presupposes the binding it belongs to already holds
/// a value, so that assignment carries no such load-bearing weight and stays an ordinary
/// candidate a test should notice the loss of.
#[test]
fn assigning_through_a_field_is_never_treated_as_settling_a_deferred_let() {
    let source = "fn f() -> i32 {
        let mut pair = (0, 0);
        pair.0 = 1;
        pair.0
    }";
    let found = mutators(source, "stmt.delete_assign");

    assert_eq!(found, vec!["stmt.delete_assign"]);
}

/// Leaving a block restores the type evidence a shadow inside it displaced. `total` is a
/// `String` inside the block and the numeric parameter after it, so the perturbation family is
/// offered on the post-block use and withheld on the in-block one. If the inner shadow outlived
/// the block, the later use would be judged a `String` and lose its perturbation — the reverse
/// of the failure the block scoping exists to prevent, and just as wrong.
#[test]
fn a_block_shadow_of_a_binding_does_not_outlive_the_block() {
    let source = "fn f(total: i32) { { let total: String = String::new(); sink(total); } sink(total); }";
    let found = mutators(source, "expr");

    assert_eq!(
        found.iter().filter(|name| **name == "expr.increment").count(),
        1,
        "only the post-block use of the numeric `total` should be perturbed: {found:?}"
    );
    assert_eq!(found.iter().filter(|name| **name == "expr.decrement").count(), 1, "{found:?}");
}

/// Leaving a block also restores the deferral state it changed. The first block re-declares
/// `scanned` with a value, lifting the deferral inside itself; the second then settles the
/// still-deferred outer `scanned`, an assignment that must stay exempt from deletion. If the
/// first block's removal outlived it, the outer `scanned` would look initialised and the
/// settling assignment would wrongly become a `stmt.delete_assign` candidate.
#[test]
fn a_block_change_to_a_deferral_does_not_outlive_the_block() {
    let source = "fn f() -> i32 {
        let scanned;
        { let scanned = 0; let _ = scanned; }
        { scanned = 1; let _ = scanned; }
        scanned
    }";
    let found = mutators(source, "stmt.delete_assign");

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn repeat_lengths_and_enum_discriminants_are_const_contexts() {
    let source = "enum E { A = 1 + 2 } fn f(n: i32) { let _ = [n + 1; 2 + 3]; }";
    let found = mutators(source, "arith");

    assert!(found.contains(&"arith.add_to_sub"), "{found:?}");
    assert_eq!(found.len(), 2, "{found:?}");
}

#[test]
fn trait_default_methods_are_mutated_but_excluded_ones_are_not() {
    let source = "trait T {
        fn f(&self) -> i32 { 1 }
        #[cfg(test)]
        fn helper(&self) -> i32 { 2 }
    }";
    let found = candidates(source, "fn_value.zero,literal.int_to_zero");

    assert!(found.iter().any(|candidate| &*candidate.item_path == "T::f"));
    assert!(found.iter().all(|candidate| &*candidate.item_path != "T::helper"));
}

#[test]
fn const_trait_defaults_are_left_inert() {
    let source = "trait T { const fn f(&self) -> i32 { 1 + 2 } }";

    assert!(candidates(source, "arith,fn_value").is_empty());
}

#[test]
fn impl_paths_handle_reference_and_non_path_self_types() {
    let source = "trait T { fn f(&self) -> i32; }
        struct S;
        impl T for &S { fn f(&self) -> i32 { 1 + 1 } }
        impl T for (S,) { fn f(&self) -> i32 { 2 + 2 } }";
    let found = candidates(source, "arith.add_to_sub");
    let paths: Vec<&str> = found.iter().map(|candidate| &*candidate.item_path).collect();

    assert!(paths.contains(&"<&S as T>::f"), "{paths:?}");
    assert!(paths.contains(&"<(S,) as T>::f"), "{paths:?}");
}

#[test]
fn borrowed_promotable_shapes_are_classified_without_touching_unary_minus() {
    let source = "fn f() -> &'static (i32, [i32; 2], &'static i32, i32) {
        &((-1), [0; 2], &3, 4)
    }";
    let found = mutators(source, "literal,unary");

    assert!(!found.contains(&"unary.remove_neg"), "{found:?}");
}

#[test]
fn function_value_replacements_cover_return_type_shapes() {
    let source = "fn unit() { work(); }
        fn explicit_unit() -> () { work(); }
        fn unsigned() -> usize { 3 }
        fn float() -> f64 { 3.0 }
        fn owned_string() -> String { make() }
        fn vec_deque() -> std::collections::VecDeque<i32> { make() }
        fn reference(x: &i32) -> &i32 { x }
        fn array() -> [i32; 1] { [1] }
        fn unknown() -> Custom { make() }";
    let found = mutators(source, "fn_value");

    for expected in [
        "fn_value.unit",
        "fn_value.zero",
        "fn_value.one",
        "fn_value.minus_one",
        "fn_value.empty_string",
        "fn_value.xyzzy_string",
        "fn_value.empty_collection",
        "fn_value.one_element",
    ] {
        assert!(found.contains(&expected), "{expected} not in {found:?}");
    }
}

#[test]
fn a_map_return_offers_an_empty_map_and_a_single_pairing() {
    // A map's element is a pair, so unlike an ordinary collection the one-element form has to
    // supply both a key and a value; without a test naming a `HashMap` return type directly,
    // nothing would ever exercise the branch that builds that pair rather than a bare element.
    let source = "fn f() -> std::collections::HashMap<i32, bool> { make() }";
    let found = candidates(source, "fn_value");
    let texts: Vec<_> = found.iter().map(|candidate| candidate.replacement.as_str()).collect();

    assert!(texts.iter().any(|text| text.contains("HashMap::new()")), "{texts:?}");
    assert!(
        texts
            .iter()
            .any(|text| text.contains("core::iter::once((") && text.contains(").collect()")),
        "{texts:?}"
    );
}

#[test]
fn a_map_whose_key_is_a_type_the_caller_chooses_offers_only_the_empty_map() {
    // When nothing is known about the key, there is no value to pair with one that is, and the
    // one-element form has to be withheld entirely rather than invented with half a pair
    // missing; a `Default::default()` key would compile only by accident of the type the
    // caller happened to choose.
    let source = "fn f<D>() -> std::collections::HashMap<D, i32> { make() }";
    let found = candidates(source, "fn_value");
    let texts: Vec<_> = found.iter().map(|candidate| candidate.replacement.as_str()).collect();

    assert!(texts.iter().any(|text| text.contains("HashMap::new()")), "{texts:?}");
    assert!(!texts.iter().any(|text| text.contains("core::iter::once")), "{texts:?}");
}

#[test]
fn unselected_function_values_are_filtered_at_emit_time() {
    let found = candidates("fn f() -> i32 { 2 }", "fn_value.one");

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].mutator, "fn_value.one");
}

#[test]
fn character_literals_have_focused_replacements() {
    let found = candidates("fn f() -> char { 'x' }", "literal");

    assert_eq!(
        found.iter().map(|candidate| candidate.mutator).collect::<Vec<_>>(),
        ["literal.char_to_distinct", "literal.char_to_nul"]
    );
}

#[test]
fn huge_integer_literals_skip_neighbour_replacements() {
    let found = mutators("fn f() -> u128 { 340282366920938463463374607431768211455 }", "literal");

    assert!(found.contains(&"literal.int_to_zero"));
    assert!(!found.contains(&"literal.int_increment"));
    assert!(!found.contains(&"literal.int_decrement"));
}

#[test]
fn ids_are_stable_across_reformatting() {
    let compact = "fn f(a: i32, b: i32) -> bool { a < b }";
    let spaced = "fn f(a: i32, b: i32) -> bool {\n\n    a  <  b\n\n}\n";

    let left = SourceFile::parse("test.rs", compact.to_owned()).unwrap();
    let right = SourceFile::parse("test.rs", spaced.to_owned()).unwrap();
    let selection = Selection::parse("relational").unwrap();

    let left_ids: Vec<String> = into_definitions(&left, collect(&left, &selection))
        .into_iter()
        .map(|m| m.id.to_string())
        .collect();

    let right_ids: Vec<String> = into_definitions(&right, collect(&right, &selection))
        .into_iter()
        .map(|m| m.id.to_string())
        .collect();

    assert_eq!(left_ids, right_ids);
}

#[test]
fn ids_survive_a_line_inserted_above() {
    let before = "fn f(a: i32, b: i32) -> bool { a < b }";
    let after = "// a new comment\n\nfn f(a: i32, b: i32) -> bool { a < b }";

    let left = SourceFile::parse("test.rs", before.to_owned()).unwrap();
    let right = SourceFile::parse("test.rs", after.to_owned()).unwrap();
    let selection = Selection::parse("relational").unwrap();

    let left_ids: Vec<String> = into_definitions(&left, collect(&left, &selection))
        .into_iter()
        .map(|m| m.id.to_string())
        .collect();

    let right_ids: Vec<String> = into_definitions(&right, collect(&right, &selection))
        .into_iter()
        .map(|m| m.id.to_string())
        .collect();

    assert_eq!(left_ids, right_ids);
}

#[test]
fn identical_sites_in_one_function_get_distinct_ids() {
    let source = "fn f(a: i32, b: i32) -> bool { (a < b) && (a < b) }";
    let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
    let selection = Selection::parse("relational.lt_to_le").unwrap();
    let mutants = into_definitions(&file, collect(&file, &selection));

    assert_eq!(mutants.len(), 2);
    assert_ne!(mutants[0].id, mutants[1].id);
    assert_eq!(mutants[0].occurrence, 0);
    assert_eq!(mutants[1].occurrence, 1);
}

#[test]
fn identical_sites_in_different_functions_get_distinct_ids() {
    let source = "fn f(a: i32, b: i32) -> bool { a < b }\nfn g(a: i32, b: i32) -> bool { a < b }";
    let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
    let selection = Selection::parse("relational.lt_to_le").unwrap();
    let mutants = into_definitions(&file, collect(&file, &selection));

    assert_eq!(mutants.len(), 2);
    assert_ne!(mutants[0].id, mutants[1].id);
    assert_eq!(mutants[0].occurrence, 0);
    assert_eq!(mutants[1].occurrence, 0);
}

#[test]
fn different_replacements_at_one_site_get_distinct_ids() {
    let source = "fn f(a: i32, b: i32) -> bool { a < b }";
    let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
    let selection = Selection::parse("relational").unwrap();
    let mutants = into_definitions(&file, collect(&file, &selection));

    assert_eq!(mutants.len(), 2);
    assert_ne!(mutants[0].id, mutants[1].id);
}

#[test]
fn mutants_carry_line_and_column() {
    let source = "fn f(a: i32, b: i32) -> bool {\n    a < b\n}";
    let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
    let selection = Selection::parse("relational.lt_to_le").unwrap();
    let mutants = into_definitions(&file, collect(&file, &selection));

    assert_eq!(mutants[0].site.line, 2);
    assert_eq!(mutants[0].site.column, 5);
}

#[test]
fn doc_comments_are_not_string_literals() {
    // A doc comment is desugared into `#[doc = "..."]`, so a visitor that walks attributes
    // reports every line of documentation in the tree as a mutable string.
    let source = "/// documentation\nfn f() {}";

    assert!(candidates(source, "literal").is_empty());
}

#[test]
fn attribute_arguments_are_not_mutated() {
    let source = "#[deprecated(note = \"use g instead\", since = \"1.0\")]\nfn f() {}";

    assert!(candidates(source, "all").is_empty());
}

#[test]
fn string_literals_in_real_code_are_still_mutated() {
    let source = "/// documentation\nfn f() -> &'static str { \"hello\" }";
    let found = mutators(source, "literal.str_to_empty");

    assert_eq!(found, vec!["literal.str_to_empty"]);
}

#[test]
fn an_empty_file_yields_nothing() {
    assert!(candidates("", "all").is_empty());
}

#[test]
fn a_file_of_only_types_yields_nothing() {
    assert!(candidates("struct S { a: i32 } enum E { A, B }", "all").is_empty());
}

// ---- Match guards. -----------------------------------------------------------------------

#[test]
fn a_match_guard_is_mutated_the_way_a_branch_condition_is() {
    let source = "fn f(v: i32) -> i32 { match v { n if n > 0 => n, _ => 0 } }";
    let found = mutators(source, "match_guard");

    // Without this family a guard is the one condition in the language nothing asks about, so a
    // suite that never exercises the guarded case scores as though it had.
    assert!(found.contains(&"match_guard.negate"), "{found:?}");
    assert!(found.contains(&"match_guard.always_true"), "{found:?}");
    assert!(found.contains(&"match_guard.always_false"), "{found:?}");
}

#[test]
fn a_comparison_inside_a_match_guard_receives_relational_mutants() {
    let source = "fn f(v: i32) -> i32 { match v { n if n > 0 => n, _ => 0 } }";
    let found = candidates(source, "relational");

    assert_eq!(
        found
            .iter()
            .map(|candidate| (candidate.mutator, candidate.replacement.as_str()))
            .collect::<Vec<_>>(),
        [("relational.gt_to_ge", "(n) >= (0)"), ("relational.gt_to_lt", "(n) < (0)"),]
    );
}

#[test]
fn a_pattern_literal_before_a_match_guard_is_not_mutated() {
    let source = "fn f(v: i32, enabled: bool) -> i32 { match v { 1 if enabled => v, _ => v } }";

    assert!(candidates(source, "literal").is_empty());
}

#[test]
fn an_unguarded_arm_offers_no_guard_mutants() {
    let source = "fn f(v: i32) -> i32 { match v { 1 => 1, _ => 0 } }";

    assert!(candidates(source, "match_guard").is_empty());
}

#[test]
fn a_guard_that_is_already_a_literal_is_not_replaced_by_that_literal() {
    let source = "fn f(v: i32) -> i32 { match v { n if true => n, _ => 0 } }";
    let found = mutators(source, "match_guard");

    // Replacing `true` with `true` is the original program, which can never be caught and
    // would sit in the report as a permanent survivor.
    assert!(!found.contains(&"match_guard.always_true"), "{found:?}");
    assert!(found.contains(&"match_guard.always_false"), "{found:?}");
}

// ---- Match arms. -------------------------------------------------------------------------

#[test]
fn an_arm_before_a_wildcard_can_be_stopped_from_matching() {
    let source = "fn f(v: i32) -> i32 { match v { 1 => 10, 2 => 20, _ => 0 } }";
    let found = candidates(source, "match_arm");

    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found.iter().all(|c| c.shape == Shape::Arm), "{found:?}");
}

#[test]
fn the_wildcard_itself_is_never_stopped_from_matching() {
    let source = "fn f(v: i32) -> i32 { match v { 1 => 10, _ => 0 } }";
    let found = candidates(source, "match_arm");

    // Guarding the wildcard leaves the match non-exhaustive, which is a compile error rather
    // than a question about the tests: the compiler does not count a guarded arm.
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(
        found[0].span,
        span_of(source, "1 => 10").start..span_of(source, "1 => 10").start + 1
    );
}

#[test]
fn a_match_without_a_wildcard_offers_no_arm_mutants() {
    let source = "fn f(v: bool) -> i32 { match v { true => 1, false => 0 } }";

    assert!(
        candidates(source, "match_arm").is_empty(),
        "an exhaustive match has nothing to fall through to"
    );
}

#[test]
fn an_arm_after_the_wildcard_offers_nothing() {
    let source = "fn f(v: i32) -> i32 { match v { _ => 0, 1 => 10 } }";

    // Nothing falls through to an arm the wildcard already swallowed, so the mutant would be
    // an equivalent one that survives forever.
    assert!(candidates(source, "match_arm").is_empty());
}

#[test]
fn a_guarded_arm_is_disabled_by_its_guard_rather_than_by_a_second_mutant() {
    let source = "fn f(v: i32) -> i32 { match v { n if n > 0 => n, _ => 0 } }";

    // `match_guard.always_false` already stops the arm matching. A second mutant saying the
    // same thing would double the cost of one question.
    assert!(candidates(source, "match_arm").is_empty());
}

// ---- Struct literal fields. --------------------------------------------------------------

#[test]
fn a_struct_field_is_omitted_only_when_a_base_supplies_it() {
    let source = "fn f() -> C { C { a: 1, b: 2, ..Default::default() } }";
    let found = candidates(source, "struct_field");

    assert_eq!(found.len(), 2, "{found:?}");
    assert!(
        found
            .iter()
            .any(|c| c.replacement.contains("b: 2") && !c.replacement.contains("a: 1"))
    );
    assert!(
        found
            .iter()
            .any(|c| c.replacement.contains("a: 1") && !c.replacement.contains("b: 2"))
    );
}

#[test]
fn a_struct_literal_without_a_base_offers_nothing() {
    let source = "fn f() -> C { C { a: 1, b: 2 } }";

    // Removing a field from a literal that names every one of them does not compile.
    assert!(candidates(source, "struct_field").is_empty());
}

#[test]
fn omitting_the_last_field_leaves_the_base_intact() {
    let source = "fn f() -> C { C { a: 1, ..Default::default() } }";
    let found = candidates(source, "struct_field");

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].replacement, "C { ..Default::default() }");
}

// ---- Ranges. -----------------------------------------------------------------------------

#[test]
fn a_half_open_range_offers_its_inclusive_form() {
    let source = "fn f(n: usize) -> usize { let mut t = 0; for i in 0..n { t += i; } t }";
    let found = candidates(source, "range");

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].mutator, "range.exclusive_to_inclusive");

    // Spelled as arithmetic on the endpoint rather than as `..=`, because the mutant and the
    // original share the arms of an `if` and so have to share a type.
    assert_eq!(found[0].replacement, "(0)..((n) + 1)");
}

#[test]
fn an_inclusive_range_offers_its_half_open_form() {
    let source = "fn f(n: usize) -> usize { let mut t = 0; for i in 0..=n { t += i; } t }";
    let found = candidates(source, "range");

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].mutator, "range.inclusive_to_exclusive");
    assert_eq!(found[0].replacement, "(0)..=((n) - 1)");
}

#[test]
fn a_range_with_no_end_has_no_inclusive_form_to_offer() {
    let source = "fn f(v: &[u8]) -> &[u8] { &v[1..] }";

    assert!(candidates(source, "range").is_empty());
}

#[test]
fn a_range_with_no_start_still_moves_its_boundary() {
    let source = "fn f(v: &[u8], n: usize) -> &[u8] { &v[..n] }";
    let found = candidates(source, "range");

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].replacement, "..((n) + 1)");
}

// ---- Loop exits. -------------------------------------------------------------------------

#[test]
fn break_and_continue_are_swapped_for_each_other() {
    let source = "fn f(v: &[i32]) { for x in v { if *x == 0 { continue; } if *x == 1 { break; } } }";
    let found = mutators(source, "loop.break_to_continue,loop.continue_to_break");

    assert!(found.contains(&"loop.break_to_continue"), "{found:?}");
    assert!(found.contains(&"loop.continue_to_break"), "{found:?}");
}

#[test]
fn a_break_carrying_a_value_is_left_alone() {
    let source = "fn f() -> i32 { loop { break 1; } }";

    // `continue` produces no value, so the loop would no longer have the type its context
    // requires and the mutant would be withdrawn as unviable rather than measured.
    assert!(!mutators(source, "loop.break_to_continue").contains(&"loop.break_to_continue"));
}

#[test]
fn a_labelled_break_is_left_alone_but_a_labelled_continue_is_not() {
    let source = "fn f(v: &[i32]) { 'outer: for x in v { for y in v { if x == y { continue 'outer; } break 'outer; } } }";
    let found = candidates(source, "loop");

    // A label on `continue` can only name a loop, so `break` accepts it. A label on `break`
    // may name a labelled block, which `continue` cannot leave at all.
    assert!(
        found
            .iter()
            .any(|c| c.mutator == "loop.continue_to_break" && c.replacement == "break 'outer")
    );
    assert!(!found.iter().any(|c| c.mutator == "loop.break_to_continue"));
}

#[test]
fn a_continue_is_not_changed_to_a_valueless_break_in_a_value_producing_loop() {
    let source = "fn f(flag: bool) -> i32 { loop { if flag { continue; } break 1; } }";

    assert!(candidates(source, "loop.continue_to_break").is_empty());
}

#[test]
fn a_continue_is_not_deleted_when_its_branch_would_become_unit() {
    let source = "fn f(flag: bool) -> i32 { loop { let value = if flag { continue; } else { 1 }; break value; } }";

    assert!(candidates(source, "loop.delete_continue").is_empty());
}

#[test]
fn continue_deletion_is_preserved_when_the_sibling_type_is_inferred() {
    let source = "fn f(flag: bool) { loop { let value = if flag { continue; } else { make_value() }; consume(value); } }";
    let found = candidates(source, "loop.delete_continue");

    assert_eq!(found.len(), 1, "{found:?}");
}

#[test]
fn a_labelled_continue_is_not_changed_to_a_valueless_break_in_its_value_producing_loop() {
    let source = "fn f(flag: bool) -> i32 { 'outer: loop { while flag { continue 'outer; } break 'outer 1; } }";

    assert!(candidates(source, "loop.continue_to_break").is_empty());
}

#[test]
fn a_break_or_continue_statement_can_be_deleted() {
    let source = "fn f(v: &[i32]) { for x in v { if *x == 0 { continue; } } }";
    let found = candidates(source, "loop.delete_continue");

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].shape, Shape::Stmt);
}

// ---- Focused numeric perturbation. --------------------------------------------------------

#[test]
fn a_call_argument_is_perturbed_by_one_in_both_directions() {
    let source = "fn f(n: usize) { g(n); }";
    let found = candidates(source, "expr");

    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found.iter().any(|c| c.replacement == "(n) + 1"));
    assert!(found.iter().any(|c| c.replacement == "(n) - 1"));
}

#[test]
fn a_literal_argument_is_left_to_the_literal_family() {
    let source = "fn f() { g(3); }";

    // `literal.int_increment` already offers `4` here. Offering `(3) + 1` beside it would buy
    // a second run of the whole suite for an answer already in hand.
    assert!(candidates(source, "expr").is_empty());
}

#[test]
fn a_capacity_argument_is_not_perturbed() {
    let source = "fn f(n: usize) -> Vec<u8> { Vec::with_capacity(n) }";

    // A test that noticed would be a test pinning an allocation strategy, so reporting the
    // survivor would accuse the suite of a gap it should not be asked to fill.
    assert!(candidates(source, "expr").is_empty());
}

#[test]
fn an_index_and_a_range_bound_are_perturbed() {
    let indexed = candidates("fn f(v: &[u8], i: usize) -> u8 { v[i] }", "expr");
    let bounded = candidates("fn f(v: &[u8], n: usize) -> &[u8] { &v[..n] }", "expr");

    // Two positions overlap here and both are wanted: the subscript, where being wrong by one
    // reads the neighbouring element, and the returned `u8`, where being wrong by one is the
    // classic off-by-one in the answer itself.
    assert!(indexed.iter().any(|c| c.replacement == "(i) + 1"), "{indexed:?}");

    // The element is offered too, but on the signature's word rather than on a guess about
    // what subscripting yields: `-> u8` says the returned value is a number.
    assert!(indexed.iter().any(|c| c.replacement == "(v[i]) + 1"), "{indexed:?}");

    // Take that word away and it falls silent, because nothing else here says what `v[i]` is.
    let unsaid = candidates("fn f(v: &[u8], i: usize) { g(v[i]); }", "expr");

    assert!(!unsaid.iter().any(|c| c.replacement == "(v[i]) + 1"), "{unsaid:?}");

    // The returned `&[u8]` is not a number, so only the range bound is offered.
    assert_eq!(bounded.len(), 2, "{bounded:?}");
    assert!(bounded.iter().any(|c| c.replacement == "(n) - 1"), "{bounded:?}");
}

#[test]
fn a_returned_value_is_perturbed_however_it_is_returned() {
    let trailing = candidates("fn f(n: usize) -> usize { n }", "expr");
    let explicit = candidates("fn f(n: usize) -> usize { return n; }", "expr");

    assert_eq!(trailing.len(), 2, "{trailing:?}");
    assert_eq!(explicit.len(), 2, "{explicit:?}");
}

#[test]
fn integer_literal_tails_and_explicit_returns_have_identical_mutants() {
    let describe = |source| {
        let mut found: Vec<(&'static str, String)> = candidates(source, "literal,expr")
            .into_iter()
            .map(|candidate| (candidate.mutator, candidate.replacement.to_string()))
            .collect();
        found.sort();
        found
    };

    assert_eq!(describe("fn f() -> i32 { 3 }"), describe("fn f() -> i32 { return 3 }"));
}

#[test]
fn a_returned_number_in_tail_position_perturbs_nothing() {
    // `return 5` as the body's tail has type `!`, so it passes the signature-only proof that a
    // tail is a number, but `(return 5) + 1` returns before the `+ 1` is ever reached: the
    // mutant is a twin of the original that no test could distinguish. The bare literal `5` is
    // still the literal family's to perturb; this asks only about the increment/decrement pair.
    let found = candidates("fn f() -> i32 { return 5 }", "expr.increment,expr.decrement");

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn statically_divergent_tails_perturb_nothing() {
    // Each of these leaves the function -- or spins forever -- before its supposed value is
    // used, so wrapping it in `+ 1` or `- 1` changes nothing a test could observe. The proof
    // that a numeric tail is worth perturbing has to exclude the tails that never yield one:
    // `return`, the never-returning macros, a breakless `loop`, and branches that all diverge.
    let divergent = [
        "fn f() -> i32 { panic!() }",
        "fn f() -> i32 { unreachable!() }",
        "fn f() -> i32 { todo!() }",
        "fn f() -> i32 { unimplemented!() }",
        "fn f() -> i32 { loop {} }",
        "fn f(c: bool) -> i32 { if c { return 1 } else { return 2 } }",
    ];

    for source in divergent {
        let found = candidates(source, "expr.increment,expr.decrement");

        assert!(found.is_empty(), "{source}: {found:?}");
    }
}

#[test]
fn an_ordinary_numeric_tail_still_perturbs_both_ways() {
    // The guard rejects only the tails that diverge. A plain value-producing tail is the whole
    // point of the family, and dropping its neighbours would blind the suite to an off-by-one
    // in the one place the signature guarantees a number.
    let found: Vec<String> = candidates("fn f(value: i32) -> i32 { value }", "expr.increment,expr.decrement")
        .into_iter()
        .map(|candidate| candidate.replacement.to_string())
        .collect();

    assert!(found.contains(&"(value) + 1".to_owned()), "{found:?}");
    assert!(found.contains(&"(value) - 1".to_owned()), "{found:?}");
}

#[test]
fn a_loop_that_can_break_with_a_value_is_still_perturbed() {
    // A `loop` is only rejected when it truly cannot terminate. One that breaks with a value
    // does hand a number back, so the family still owes it the increment/decrement pair; the
    // breakless check must not swallow it.
    let found = mutators("fn f() -> i32 { loop { break 5; } }", "expr.increment,expr.decrement");

    assert!(found.contains(&"expr.increment"), "{found:?}");
    assert!(found.contains(&"expr.decrement"), "{found:?}");
}

#[test]
fn a_non_numeric_argument_is_not_perturbed() {
    let source = "fn f(s: &str, c: bool, n: usize) { g(s, c, &s, |x| x, \"lit\", n); }";
    let found = candidates(source, "expr");

    // Nothing here adds to an integer except `n`. Every mutant that cannot compile costs a
    // share of a rebuild that finds nothing, so the filter is what keeps the family
    // affordable — but the one argument that does add has to survive it, or the filter has
    // bought its saving by hiding a gap in the suite.
    assert!(found.iter().all(|c| c.replacement.starts_with("(n)")), "{found:?}");
    assert!(found.iter().any(|c| c.replacement == "(n) + 1"), "{found:?}");
}

#[test]
fn numeric_perturbations_preserve_reference_results_and_allow_explicit_dereferences() {
    let found = candidates("fn f(n: &usize) { g(n); }", "expr");
    assert!(found.is_empty(), "{found:?}");

    let found = candidates("fn f(n: &usize) -> usize { *n }", "expr");
    assert!(found.iter().any(|c| c.replacement == "(*n) + 1"), "{found:?}");
}

#[test]
fn an_annotated_local_is_judged_by_the_type_the_source_wrote_down() {
    let source = "fn f() { let name: String = h(); let count: u32 = h(); g(name); g(count); }";
    let found = candidates(source, "expr");

    assert!(found.iter().any(|c| c.replacement == "(count) + 1"), "{found:?}");
    assert!(!found.iter().any(|c| c.replacement.starts_with("(name)")), "{found:?}");
}

#[test]
fn a_local_whose_type_was_never_written_down_is_left_alone_rather_than_guessed_at() {
    // Guessing that anything unaccounted for is a number was measured on this repository and
    // was wrong three times in four, which made the two perturbation operators alone 78% of
    // every mutant that failed to build. Silence is the answer when the source says nothing.
    let guessed = candidates("fn f() { let total = h(); g(total); }", "expr");

    assert!(guessed.is_empty(), "{guessed:?}");

    // But the source says a great deal short of an annotation, and the point of refusing to
    // guess is that reading what it does say has to make up the difference. An initialiser
    // this collector can type answers exactly what the annotation would have.
    let inferred = candidates("fn f(v: &[u8]) { let total = v.len(); g(total); }", "expr");

    assert!(inferred.iter().any(|c| c.replacement == "(total) + 1"), "{inferred:?}");
}

#[test]
fn a_local_used_where_only_a_number_fits_is_perturbed_without_an_annotation() {
    // Most locals carry no type and no initialiser worth reading, so the last evidence left is
    // how the name is used. Each of these uses admits nothing but a number.
    for source in [
        "fn f() { let i = h(); let _ = v[i]; g(i); }",
        "fn f() { let i = h(); let _ = i - 1; g(i); }",
        "fn f() { let i = h(); if i > 0 { g(i); } }",
        "fn f() { let i = h(); let _ = i.saturating_sub(1); g(i); }",
        "fn f() { for i in 0..8 { g(i); } }",
    ] {
        let found = candidates(source, "expr");

        assert!(found.iter().any(|c| c.replacement == "(i) + 1"), "{source}: {found:?}");
    }
}

#[test]
fn a_field_is_judged_by_the_struct_that_declares_it() {
    // A field is very often read above its own `struct`, so the declarations are gathered in a
    // pass of their own before anything is offered.
    let source = "fn f(s: S) { g(s.count, s.name); } struct S { name: String, count: usize }";
    let found = candidates(source, "expr");

    assert!(found.iter().any(|c| c.replacement == "(s.count) + 1"), "{found:?}");
    assert!(!found.iter().any(|c| c.replacement.starts_with("(s.name)")), "{found:?}");
}

#[test]
fn a_type_named_where_a_value_is_expected_is_not_perturbed() {
    let source = "fn f() { g(PhantomData, Vec::new(), items.iter(), MAX); }";
    let found = candidates(source, "expr");

    assert!(found.is_empty(), "names without numeric evidence must remain unknown: {found:?}");
}

#[test]
fn a_local_binding_does_not_leak_into_a_nested_function() {
    // A function defined inside another cannot see the outer one's locals, so reasoning from
    // them would reach a confident conclusion about a completely unrelated name.
    let source = "fn outer() { let value: String = h(); fn inner(value: u32) { g(value); } }";
    let found = candidates(source, "expr");

    assert!(found.iter().any(|c| c.replacement == "(value) + 1"), "{found:?}");
}

#[test]
fn a_default_is_not_invented_for_a_type_the_caller_chooses() {
    // `D::Error` is whatever the caller's deserializer says it is, and nothing promises it has
    // a `Default`. On a serde-shaped API this was the single largest source of mutants that
    // could not compile.
    let source = "fn f<D: Reader>(d: D) -> Result<usize, D::Error> { g(d); Ok(1) }";
    let found = candidates(source, "fn_value");

    assert!(
        !found.iter().any(|c| c.replacement.contains("Err(Default::default())")),
        "{found:?}"
    );

    // The other half of the return type is concrete, so it keeps everything it had. A rule
    // that took the whole signature out would stop asking whether the value is tested at all.
    assert!(found.iter().any(|c| c.replacement == "Ok(0)"), "{found:?}");
}

#[test]
fn a_default_is_still_invented_for_a_parameter_declared_to_have_one() {
    // The promise this rule looks for was made explicitly, so the mutant it would otherwise
    // withhold compiles and is worth offering.
    let source = "fn f<T: Default>(t: T) -> Result<usize, T> { g(t); Ok(1) }";
    let found = candidates(source, "fn_value");

    assert!(found.iter().any(|c| c.replacement == "Err(Default::default())"), "{found:?}");
}

#[test]
fn a_default_is_not_invented_for_a_trait_object() {
    // `dyn Reader` names a capability rather than a type; there is no `default()` to call.
    let found = candidates("fn f() -> Box<dyn Reader> { h() }", "fn_value");

    assert!(!found.iter().any(|c| c.replacement.contains("Default::default()")), "{found:?}");
}

#[test]
fn an_unresolved_associated_type_of_self_is_not_given_a_default() {
    // `Self::Value` looks like `D::Error` but is not: inside an `impl` it resolves to a type
    // that block chose, which often does have a `Default`. Treating it as abstract cost six
    // mutants a real suite had caught.
    let source = "impl Visitor for V { fn visit(self) -> Result<Self::Value, u8> { h() } }";
    let found = candidates(source, "fn_value");

    assert!(!found.iter().any(|c| c.replacement == "Ok(Default::default())"), "{found:?}");
}

#[test]
fn perturbation_is_on_by_default() {
    let source = "fn f(n: usize) { g(n); }";
    let found = mutators(source, "@default");

    assert!(found.contains(&"expr.increment"), "{found:?}");
}

#[test]
fn option_and_result_construction_is_mutated_both_ways() {
    let found = mutators(
        "fn f(flag: bool) { let _: Option<u8> = if flag { Some(1) } else { None }; }",
        "option",
    );

    assert!(found.contains(&"option.some_to_none"), "{found:?}");
    assert!(found.contains(&"option.none_to_some"), "{found:?}");

    let found = mutators(
        "fn f(flag: bool) { let _: Result<u8, u8> = if flag { Ok(1) } else { Err(2) }; }",
        "result",
    );

    assert!(found.contains(&"result.ok_to_err"), "{found:?}");
    assert!(found.contains(&"result.err_to_ok"), "{found:?}");
}

#[test]
fn explicit_expected_types_reject_impossible_default_payloads() {
    let source = "
        fn f(flag: bool) {
            let _: Option<std::time::Instant> = if flag { None } else { Some(std::time::Instant::now()) };
            let _: Result<u32, std::io::Error> = Ok(1);
            let _: Result<std::time::Instant, u32> = Err(1);
        }
    ";
    let found = mutators(source, "option.none_to_some,result.ok_to_err,result.err_to_ok");

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn explicit_return_types_reject_impossible_default_payloads() {
    let source = "
        fn tail() -> Option<std::time::Instant> { None }
        fn explicit() -> Option<std::time::Instant> { return None; }
        fn nested() {
            fn inner() -> Option<std::time::Instant> { None }
            let closure = || -> Option<std::time::Instant> { None };
            consume((inner, closure));
        }
    ";
    let found = candidates(source, "option.none_to_some");

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn explicit_return_types_keep_defaultable_option_payloads() {
    let source = "
        fn outer() -> Option<u32> {
            fn inner() -> Option<u32> { None }
            let closure = || -> Option<u32> { return None; };
            consume((inner, closure));
            None
        }
    ";
    let found = candidates(source, "option.none_to_some");

    assert_eq!(found.len(), 3, "{found:?}");
}

#[test]
fn bounded_value_flow_shapes_produce_only_in_bounds_candidates() {
    const BODIES: &[&str] = &[
        "let result: usize = value; result",
        "let result = (value); result",
        "let result = { value }; result",
        "let result = if ready { value } else { fallback }; result",
        "let result = option.map_or(fallback, |item| item); result",
        "let mut result = fallback; result = value; result",
        "return value;",
    ];
    const SELECTIONS: &[&str] = &[
        "literal.int_decrement,expr.increment,expr.decrement",
        "fn_value,assign_value.default",
        "fallback,return_value.default",
    ];

    bolero::check!().with_type::<(u8, u8)>().for_each(|(body_index, selection_index)| {
        let body = BODIES[usize::from(*body_index) % BODIES.len()];
        let selection = SELECTIONS[usize::from(*selection_index) % SELECTIONS.len()];
        let source = format!("fn value_flow(value: usize, fallback: usize, ready: bool, option: Option<usize>) -> usize {{ {body} }}");

        for candidate in candidates(&source, selection) {
            assert!(candidate.span.start <= candidate.span.end, "{candidate:?}");
            assert!(candidate.span.end <= source.len(), "{candidate:?}");
            assert!(source.is_char_boundary(candidate.span.start), "{candidate:?}");
            assert!(source.is_char_boundary(candidate.span.end), "{candidate:?}");
        }
    });
}

#[test]
fn syntax_type_evidence_withholds_only_proven_incompatible_numeric_mutations() {
    let source = r#"
                use std::ops::Range;
                use std::time::Instant;
                struct Record { at: usize, text: String, when: Instant }
                fn takes_index(_: usize) {}
                fn f(record: Record, signed: i32, unknown: impl core::ops::Add<Output = i32> + Copy) {
                    let local: usize = 0;
                    let signed_zero: i32 = 0;
                    let range: Range<usize> = 0..1;
                    takes_index(0);
                    unknown_call(0);
                    let _ = [1][0];
                    let _ = Record { at: 0, text: String::new(), when: Instant::now() };
                    let _ = record.text + "x";
                    let _ = record.when + std::time::Duration::from_secs(1);
                    let _ = signed + signed;
                    let _ = unknown + unknown;
                    consume((local, signed_zero, range));
                }
            "#;
    let found = candidates(source, "literal.int_decrement,arith.add_to_mul");
    let originals: Vec<_> = found.iter().map(|candidate| &source[candidate.span.clone()]).collect();

    assert_eq!(
        found
            .iter()
            .filter(|candidate| candidate.mutator == "literal.int_decrement" && candidate.replacement == "-1")
            .count(),
        2,
        "signed and unknown unsuffixed zero remain while every proven unsigned zero is withheld: {found:?}"
    );
    let multiplications = found.iter().filter(|candidate| candidate.mutator == "arith.add_to_mul").count();
    assert_eq!(multiplications, 2, "signed and unresolved overloaded additions remain: {found:?}");
    assert_eq!(
        originals.iter().filter(|original| **original == "0").count(),
        2,
        "only the signed and unresolved zero sites remain: {originals:?}"
    );
    assert!(originals.contains(&"signed + signed"), "{originals:?}");
    assert!(originals.contains(&"unknown + unknown"), "{originals:?}");
}

#[test]
fn qualified_primitive_named_aliases_do_not_prove_signedness() {
    for source in [
        "mod m { pub type i32 = u32; } fn f() -> m::i32 { 0 }",
        "use crate::types::i32; fn f() -> i32 { 0 }",
    ] {
        assert!(
            candidates(source, "@default")
                .iter()
                .all(|candidate| candidate.mutator != "literal.int_decrement")
        );
        let explicit = candidates(source, "literal.int_decrement,fn_value");
        assert!(
            explicit.iter().all(|candidate| candidate.confidence == Confidence::Optimistic),
            "{source}: {explicit:?}"
        );
        assert!(explicit.iter().any(|candidate| candidate.mutator == "fn_value.minus_one"));
    }
}

#[test]
fn unsigned_zero_inference_does_not_cross_function_or_binding_scopes() {
    let source = r"
        struct Record { count: usize }
        fn takes_index(_: usize) {}
        fn signed_shadow() { let i: i32 = 0; consume(i); }
        fn f(data: &[u8], text: &str, names: usize, option: Option<usize>, values: &[usize]) {
            let mut i = 0;
            consume(data[i]);
            let mut cursor = 1;
            cursor = 0;
            consume(&text[..cursor]);
            consume(names == 0);
            takes_index(0);
            let _ = Record { count: 0 };
            consume(&data[..option.map_or(0, |i| i + 1)]);
            let total = values.iter().map(|_| 0).sum();
            consume(&data[..total]);
            let signed: i32 = 0;
            consume(signed);
            unknown(0);
        }
    ";
    let found = candidates(source, "literal.int_decrement");
    let negative_zeros = found.iter().filter(|candidate| candidate.replacement == "-1").count();

    assert_eq!(
        negative_zeros, 3,
        "file-wide name reuse must not make unrelated or shadowed bindings unsigned: {found:?}"
    );
}

#[test]
fn explicit_non_numeric_types_veto_numeric_use_guesses_and_local_call_arguments() {
    let source = r"
        fn takes_text(_: &str) {}
        fn takes_option(_: Option<usize>) {}
        fn f(newline: &str, position: Option<usize>) {
            takes_text(newline);
            takes_option(position);
            consume(newline, position);
        }
    ";

    assert!(candidates(source, "expr.increment,expr.decrement").is_empty());
}

#[test]
fn textual_and_temporal_additions_keep_only_compatible_arithmetic_replacements() {
    let source = r#"
        use std::time::{Duration, Instant};
        fn f(when: Instant, number: i32, unknown: impl core::ops::Add<Output = i32> + Copy) {
            consume("a".to_owned() + "b");
            consume(String::from("a") + "b");
            consume(when + Duration::from_secs(1));
            consume(number + 1);
            consume(unknown + unknown);
        }
    "#;
    let found = candidates(source, "arith.add_to_sub,arith.add_to_mul");

    assert_eq!(
        found.len(),
        5,
        "the valid `Instant + Duration` to subtraction replacement remains: {found:?}"
    );
    assert!(
        found
            .iter()
            .any(|candidate| candidate.mutator == "arith.add_to_sub" && candidate.replacement.contains("when")),
        "{found:?}"
    );
    assert!(
        !found
            .iter()
            .any(|candidate| candidate.mutator == "arith.add_to_mul" && candidate.replacement.contains("when")),
        "{found:?}"
    );
}

#[test]
fn local_types_with_temporal_names_do_not_lose_arithmetic_candidates() {
    let source = "struct Duration; fn f(left: Duration, right: Duration) { consume(left + right); }";
    let found = candidates(source, "arith.add_to_sub,arith.add_to_mul");

    assert_eq!(found.len(), 2, "{found:?}");
}

#[test]
fn unshadowed_prelude_string_keeps_only_compatible_arithmetic_replacements() {
    let found = candidates(
        "fn f(left: String, right: &str) { consume(left + right); }",
        "arith.add_to_sub,arith.add_to_mul",
    );
    assert!(found.is_empty(), "{found:?}");

    let local = candidates(
        "struct String; fn f(left: String, right: String) { consume(left + right); }",
        "arith.add_to_sub,arith.add_to_mul",
    );
    assert_eq!(local.len(), 2, "{local:?}");
}

#[test]
fn let_else_and_value_required_loops_reject_type_breaking_mutations() {
    let source = r"
        fn value() -> i32 { loop { continue; } }
        fn scan(values: &[Option<i32>]) {
            for value in values {
                let Some(value) = value else { continue; };
                consume(value);
            }
            loop { continue; }
        }
    ";
    let found = candidates(source, "loop.continue_to_break,loop.delete_continue");

    assert_eq!(
        found
            .iter()
            .filter(|candidate| candidate.mutator == "loop.continue_to_break")
            .count(),
        2,
        "the let-else and ordinary unit-loop replacements remain viable: {found:?}"
    );
    assert_eq!(
        found.iter().filter(|candidate| candidate.mutator == "loop.delete_continue").count(),
        2,
        "the let-else tail is load-bearing while both loop tails remain deletable: {found:?}"
    );
}

#[test]
fn last_to_first_requires_a_receiver_with_a_proven_first_method() {
    let source = r"
        fn slice(values: &[u8]) { consume(values.last()); }
        fn vector(values: Vec<u8>) { consume(values.last()); }
        fn iterator(text: &str) { consume(text.split_whitespace().last()); }
        fn unknown<T: Iterator<Item = u8>>(values: T) { consume(values.last()); }
    ";
    let found = candidates(source, "iter.last_to_first");

    assert_eq!(found.len(), 2, "only slice and Vec receivers prove `.first()`: {found:?}");
    assert!(found.iter().all(|candidate| candidate.replacement.contains(".first()")));
}

#[test]
fn match_sibling_protection_reads_block_local_types() {
    for (locals, tail, expected) in [
        ("let x = true;", "x", 0),
        ("let x: bool = true;", "x", 0),
        ("let x = true; let y = x;", "y", 0),
        ("let (x, _) = (true, ());", "x", 0),
        ("let x = \"text\";", "x", 0),
        ("let x = ();", "x", 1),
        ("#[cfg(any())] let x = true; let x = ();", "x", 1),
    ] {
        let source = format!(
            "fn f(x: u8, flag: bool) {{ loop {{ let _ = match flag {{ true => {{ {locals} {tail} }}, false => {{ continue; }} }}; }} }}"
        );
        let found = candidates(&source, "loop.delete_continue");
        assert_eq!(found.len(), expected, "{source}: {found:?}");
    }
}

#[test]
fn match_sibling_protection_reads_successful_let_else_bindings() {
    for (ty, pattern, expected) in [("bool", "Some(x)", 0), ("()", "Some(x)", 1), ("(bool, ())", "Some((x, _))", 0)] {
        let source = format!(
            "fn f(value: Option<{ty}>, flag: bool) {{ loop {{ let _ = match flag {{ true => {{ let {pattern} = value else {{ continue; }}; x }}, false => {{ continue; }} }}; }} }}"
        );
        let found = candidates(&source, "loop.delete_continue");
        assert_eq!(found.len(), expected, "{source}: {found:?}");
    }
}

#[test]
fn match_sibling_protection_preserves_inherited_source_imports() {
    for (root, opening, closing) in [("crate", "", ""), ("self", "", ""), ("super", "mod nested {", "}")] {
        for import in ["use v::VALUE;", "use v as w; use w::VALUE;"] {
            let source = format!(
                "mod values {{ pub const VALUE: bool = true; }} {opening} use {root}::values as v; fn f(flag: bool) {{ loop {{ let _ = match flag {{ true => {{ {import} VALUE }}, false => {{ continue; }} }}; }} }} {closing}"
            );
            let found = candidates(&source, "loop.delete_continue");
            assert!(found.is_empty(), "{source}: {found:?}");
        }
    }
}

#[test]
fn match_sibling_protection_resolves_extern_self_aliases_from_the_crate_root() {
    for (root, inner, expected) in [("()", "bool", 1), ("bool", "()", 0)] {
        let value = |ty| if ty == "bool" { "true" } else { "()" };
        let source = format!(
            "const VALUE: {root} = {}; mod inner {{ extern crate self as this; const VALUE: {inner} = {}; fn f(flag: bool) {{ loop {{ let _ = match flag {{ true => {{ use this::VALUE; VALUE }}, false => {{ continue; }} }}; }} }} }}",
            value(root),
            value(inner)
        );
        let found = candidates(&source, "loop.delete_continue");
        assert_eq!(found.len(), expected, "{source}: {found:?}");
    }
}

#[test]
fn absolute_self_alias_value_imports_preserve_declaration_evidence() {
    for (import, value) in [("use ::this::VALUE;", "VALUE"), ("use ::this::VALUE as IMPORTED;", "IMPORTED")] {
        let source =
            format!("extern crate self as this; const VALUE: &bool = &true; mod caller {{ fn f() -> bool {{ {import} !{value} }} }}");
        let found = candidates(&source, "unary.remove_not");
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        assert_eq!(found[0].replacement, format!("*({value})"), "{source}");
        assert_eq!(found[0].confidence, Confidence::Proven, "{source}");
        for (ty, initializer, expected) in [("bool", "true", 0), ("()", "()", 1)] {
            let source = format!(
                "extern crate self as this; const VALUE: {ty} = {initializer}; mod caller {{ fn f(flag: bool) {{ loop {{ let _ = match flag {{ true => {{ {import} {value} }}, false => {{ continue; }} }}; }} }} }}"
            );
            let found = candidates(&source, "loop.delete_continue");
            assert_eq!(found.len(), expected, "{source}: {found:?}");
        }
    }
    let source = "const VALUE: &bool = &true; mod std { pub mod u8 { pub const MAX: &bool = &true; } } fn f() -> u8 { use ::std::u8::MAX as VALUE; !VALUE }";
    let found = candidates(source, "unary.remove_not");
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].replacement, "VALUE");
    assert_eq!(found[0].confidence, Confidence::Optimistic);
}

#[test]
fn mixed_primitive_roots_preserve_match_branch_agreement() {
    for (ty, value) in [("bool", "true"), ("char", "'x'"), ("&'static str", "\"text\"")] {
        for (binding, literal) in [
            ("x", "{ extern crate std as core; VALUE }"),
            ("{ extern crate std as core; x }", "VALUE"),
        ] {
            let literal = literal.replace("VALUE", value);
            let source = format!(
                "fn f(x: {ty}, a: bool, b: bool) {{ loop {{ let _ = match a {{ true => match b {{ true => {binding}, false => {literal} }}, false => {{ continue; }} }}; }} }}"
            );
            let found = candidates(&source, "loop.delete_continue");
            assert!(found.is_empty(), "{source}: {found:?}");
        }
    }
}

#[test]
fn composite_match_branches_preserve_frozen_element_evidence() {
    for root in ["core", "std"] {
        for (binding, literal) in [("(x,)", "(false,)"), ("(&x,)", "(&false,)")] {
            let source = format!(
                "fn f(x: bool, a: bool, b: bool) {{ extern crate self as {root}; loop {{ let _ = match a {{ true => match b {{ true => {binding}, false => {literal} }}, false => {{ continue; }} }}; }} }}"
            );
            let found = candidates(&source, "loop.delete_continue");
            assert!(found.is_empty(), "{source}: {found:?}");
        }
    }
}

#[test]
fn source_constructor_paths_freeze_before_composite_inference() {
    for (declaration, suffix) in [
        ("pub struct Value;", ""),
        ("pub struct Value();", "()"),
        ("pub struct Value {}", " {}"),
    ] {
        let source = format!(
            "mod values {{ {declaration} }} fn f(a: bool, b: bool) {{ loop {{ let _ = match a {{ true => match b {{ true => (crate::values::Value{suffix},), false => {{ use crate::values as local; (local::Value{suffix},) }} }}, false => {{ continue; }} }}; }} }}"
        );
        let found = candidates(&source, "loop.delete_continue");
        assert!(found.is_empty(), "{source}: {found:?}");
    }
}

#[test]
fn character_literals_ignore_aliases_in_match_branch_scopes() {
    for alias in ["()", "u8"] {
        let source = format!(
            "fn f(a: bool, b: bool) {{ loop {{ let _ = match a {{ true => match b {{ true => {{ type char = {alias}; 'x' }}, false => 'y' }}, false => {{ continue; }} }}; }} }}"
        );
        let found = candidates(&source, "loop.delete_continue");
        assert!(found.is_empty(), "{source}: {found:?}");
    }
}

#[test]
fn absolute_string_result_evidence_ignores_local_type_root_shadows() {
    for (declaration, generics) in [("struct std;", ""), ("type std = ();", ""), ("", "<std>"), ("", "<std: Default>")] {
        let source = format!(
            "fn f{generics}(flag: bool) {{ loop {{ let _ = match flag {{ true => {{ {declaration} \"text\".to_owned() }}, false => {{ continue; }} }}; }} }}"
        );
        let found = candidates(&source, "loop.delete_continue");
        assert!(found.is_empty(), "{source}: {found:?}");
    }
}

#[test]
fn absolute_value_imports_do_not_resolve_against_source_modules() {
    let declarations = "const io: () = (); mod std { pub const io: bool = true; }";
    let source = format!(
        "{declarations} fn work() {{}} fn f(flag: bool) {{ match flag {{ true => {{ use ::std::io; io }}, false => {{ work(); }} }} }}"
    );
    let found = candidates(&source, "stmt.delete_call");
    assert_eq!(found.len(), 1, "{source}: {found:?}");

    for (import, expected) in [("::std::io", 1), ("crate::std::io", 0)] {
        let source = format!(
            "{declarations} fn f(flag: bool) {{ loop {{ let _ = match flag {{ true => {{ use {import}; io }}, false => {{ continue; }} }}; }} }}"
        );
        let found = candidates(&source, "loop.delete_continue");
        assert_eq!(found.len(), expected, "{source}: {found:?}");
    }
}

#[test]
fn bare_primitive_evidence_ignores_out_of_scope_external_alias_names() {
    let source = "fn outer() { extern crate self as bool; mod nested { pub fn f(x: &bool) -> bool { !x } } }";
    let found = candidates(source, "unary.remove_not");
    assert_eq!(found.len(), 1, "{source}: {found:?}");
    assert_eq!(found[0].replacement, "*(x)");
}

#[test]
fn operator_rhs_matching_compares_mixed_root_primitive_identities() {
    for (rhs, expression) in [("u8", "b as u8"), ("(u8,)", "(b as u8,)"), ("Box<u8>", "Box::new(b as u8)")] {
        for (output, expected) in [("A", 1), ("B", 0)] {
            let source = format!(
                "struct A; struct B; impl ::core::ops::Add<{rhs}> for A {{ type Output = A; fn add(self, _: {rhs}) -> A {{ unreachable!() }} }} impl ::core::ops::Sub<{rhs}> for A {{ type Output = {output}; fn sub(self, _: {rhs}) -> {output} {{ unreachable!() }} }} fn f(a: A, b: u8) -> A {{ extern crate std as core; a + ({expression}) }}"
            );
            let found = candidates(&source, "arith.add_to_sub");
            assert_eq!(found.len(), expected, "{source}: {found:?}");
        }
    }
}

#[test]
fn constructor_payloads_preserve_frozen_operands_across_caller_rebinding() {
    for (rhs, expression) in [
        ("Box<u8>", "Box::new(b)"),
        ("Box<Box<u8>>", "Box::new(Box::new(b))"),
        ("::std::rc::Rc<u8>", "::std::rc::Rc::new(b)"),
    ] {
        for (output, expected) in [("A", 1), ("B", 0)] {
            let source = format!(
                "struct A; struct B; impl ::core::ops::Add<{rhs}> for A {{ type Output = A; fn add(self, _: {rhs}) -> A {{ self }} }} impl ::core::ops::Sub<{rhs}> for A {{ type Output = {output}; fn sub(self, _: {rhs}) -> {output} {{ {output} }} }} fn f(a: A, b: u8) -> A {{ extern crate self as core; a + {expression} }}"
            );
            let found = candidates(&source, "arith.add_to_sub");
            assert_eq!(found.len(), expected, "{source}: {found:?}");
        }
    }
}

#[test]
fn operator_outputs_distinguish_source_local_extern_roots() {
    for root in ["core", "this"] {
        let standard = "std";
        for (output, expected) in [
            (format!("::{standard}::option::Option<u8>"), 0),
            (format!("::{root}::option::Option<u8>"), 1),
            (format!("{root}::option::Option<u8>"), 1),
            ("crate::option::Option<u8>".to_owned(), 1),
        ] {
            let source = format!(
                "extern crate self as {root}; mod option {{ pub struct Option<T>(pub ::{standard}::marker::PhantomData<T>); }} struct A; impl ::{standard}::ops::Add<u8> for A {{ type Output = ::{root}::option::Option<u8>; fn add(self, _: u8) -> Self::Output {{ unreachable!() }} }} impl ::{standard}::ops::Sub<u8> for A {{ type Output = {output}; fn sub(self, _: u8) -> Self::Output {{ unreachable!() }} }} fn f(a: A, b: u8) -> ::{root}::option::Option<u8> {{ a + b }}"
            );
            let found = candidates(&source, "arith.add_to_sub");
            assert_eq!(found.len(), expected, "{source}: {found:?}");
        }
    }
}

#[test]
fn indexed_absolute_local_aliases_ignore_lexical_alias_rebinding() {
    for root in ["core", "this"] {
        let source = format!(
            "extern crate self as {root}; struct Owner; impl Owner {{ fn unwrap(self) -> &'static bool {{ &true }} }} mod fake {{ pub struct Owner; impl Owner {{ pub fn unwrap(self) -> u8 {{ 1 }} }} }} mod caller {{ use crate::fake as {root}; fn value() -> ::{root}::Owner {{ crate::Owner }} fn f() -> bool {{ !value().unwrap() }} }}"
        );
        let found = candidates(&source, "unary.remove_not");
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        assert_eq!(found[0].replacement, "*(value().unwrap())", "{source}");
    }
}

#[test]
fn imported_constants_override_hidden_binding_import_context() {
    for (name, import) in [
        ("VALUE", "use crate::values::VALUE;"),
        ("RENAMED", "use crate::values::VALUE as RENAMED;"),
    ] {
        for expression in [name.to_owned(), format!("({name})")] {
            let source = format!(
                "mod values {{ pub const VALUE: Option<&'static bool> = Some(&true); }} fn f() -> bool {{ extern crate self as std; let {name} = (); {{ {import} !{expression}.unwrap() }} }}"
            );
            let found = candidates(&source, "unary.remove_not");
            assert_eq!(found.len(), 1, "{source}: {found:?}");
            assert_eq!(found[0].replacement, format!("*({expression}.unwrap())"));
        }
    }
}

#[test]
fn concrete_wrapper_alias_constructors_preserve_owner_arguments() {
    for (aliases, rhs, expression) in [
        ("type Flags = Box<bool>;", "Box<bool>", "Flags::new(true)"),
        ("type Flags = Box<u16>;", "Box<u16>", "Flags::new(1)"),
        (
            "type Inner = Box<bool>; type Flags = Box<Inner>;",
            "Box<Box<bool>>",
            "Flags::new(Inner::new(true))",
        ),
        ("type Flags = ::std::rc::Rc<bool>;", "::std::rc::Rc<bool>", "Flags::new(true)"),
        ("type Flags<T> = Box<T>;", "Box<bool>", "Flags::<bool>::new(true)"),
        ("", "Box<bool>", "Box::<bool>::new(true)"),
        ("", "Box<Box<bool>>", "Box::<Box::<bool>>::new(Box::<bool>::new(true))"),
    ] {
        for (output, expected) in [("A", 1), ("B", 0)] {
            let source = format!(
                "{aliases} struct A; struct B; impl ::core::ops::Add<{rhs}> for A {{ type Output = A; fn add(self, _: {rhs}) -> A {{ self }} }} impl ::core::ops::Sub<{rhs}> for A {{ type Output = {output}; fn sub(self, _: {rhs}) -> {output} {{ {output} }} }} fn f(a: A) -> A {{ a + {expression} }}"
            );
            let found = candidates(&source, "arith.add_to_sub");
            assert_eq!(found.len(), expected, "{source}: {found:?}");
        }
    }
}

#[test]
fn extern_self_field_types_retain_borrowed_method_outputs() {
    for owner in ["this::Owner", "::this::Owner"] {
        let source = format!(
            "extern crate self as this; struct Owner; impl Owner {{ fn unwrap(self) -> &'static bool {{ &true }} }} struct Holder {{ owner: {owner} }} fn f(holder: Holder) -> bool {{ !holder.owner.unwrap() }}"
        );
        let found = candidates(&source, "unary.remove_not");
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        assert_eq!(found[0].replacement, "*(holder.owner.unwrap())");
    }
}

#[test]
fn field_backed_method_chains_use_output_declaration_context() {
    for method in ["unwrap", "build"] {
        for receiver in ["h.maker", "(h.maker)"] {
            let source = format!(
                "struct Maker; impl Maker {{ fn {method}(self) -> Option<&'static bool> {{ Some(&true) }} }} mod caller {{ extern crate self as std; struct Holder {{ maker: crate::Maker }} fn f(h: Holder) -> bool {{ !{receiver}.{method}().unwrap() }} }}"
            );
            let found = candidates(&source, "unary.remove_not");
            assert_eq!(found.len(), 1, "{source}: {found:?}");
            assert_eq!(found[0].replacement, format!("*({receiver}.{method}().unwrap())"));
        }
    }
}

#[test]
fn absolute_option_fields_do_not_borrow_lexical_lookalike_methods() {
    let source = "struct Holder { value: Option<&'static bool> } mod fake { pub mod option { pub struct Option; impl Option { pub fn unwrap(self) -> u8 { 1 } } } } fn f(holder: Holder) -> bool { use crate::fake as std; !holder.value.unwrap() }";
    let found = candidates(source, "unary.remove_not");
    assert_eq!(found.len(), 1, "{source}: {found:?}");
    assert_eq!(found[0].replacement, "*(holder.value.unwrap())");
}

#[test]
fn genuine_extern_roots_cannot_supply_source_local_option_methods() {
    let source = "extern crate std; struct Holder { value: Option<&'static bool> } mod option { pub struct Option; impl Option { pub fn unwrap(self) -> u8 { 1 } } } fn f(holder: Holder) -> bool { !holder.value.unwrap() }";
    let found = candidates(source, "unary.remove_not");
    assert_eq!(found.len(), 1, "{source}: {found:?}");
    assert_eq!(found[0].replacement, "*(holder.value.unwrap())");
}

#[test]
fn frozen_io_result_fields_do_not_borrow_lexical_lookalike_methods() {
    let source = "struct Holder { value: ::std::io::Result<&'static bool> } mod fake { pub mod result { pub struct Result; impl Result { pub fn unwrap(self) -> u8 { 1 } } } } fn f(holder: Holder) -> bool { use crate::fake as std; !holder.value.unwrap() }";
    let found = candidates(source, "unary.remove_not");
    assert_eq!(found.len(), 1, "{source}: {found:?}");
    assert_eq!(found[0].replacement, "*(holder.value.unwrap())");
}

#[test]
fn frozen_fields_preserve_declaration_roots_under_block_local_extern_self_aliases() {
    for (definition, field) in [
        ("struct Holder { value: Option<&'static bool> }", "holder.value"),
        ("struct Holder(Option<&'static bool>);", "holder.0"),
        ("struct Holder { value: ::std::io::Result<&'static bool> }", "holder.value"),
    ] {
        let source = format!(
            "{definition} mod option {{ pub struct Option; impl Option {{ pub fn unwrap(self) -> u8 {{ 1 }} }} }} fn f(holder: Holder) -> bool {{ extern crate self as std; !{field}.unwrap() }}"
        );
        let found = candidates(&source, "unary.remove_not");
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        assert_eq!(found[0].replacement, format!("*({field}.unwrap())"));
    }
}

#[test]
fn absolute_crate_root_extern_self_aliases_retain_nominal_methods() {
    for root in ["this", "std"] {
        let source = format!(
            "#![no_std] extern crate self as {root}; struct Owner; impl Owner {{ fn unwrap(self) -> &'static bool {{ &true }} }} mod nested {{ fn f(owner: ::{root}::Owner) -> bool {{ !owner.unwrap() }} }}"
        );
        let found = candidates(&source, "unary.remove_not");
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        assert_eq!(found[0].replacement, "*(owner.unwrap())");
    }
}

#[test]
fn genuine_external_operator_outputs_do_not_become_local_crate_aliases() {
    for (root, traits) in [("core", "std"), ("std", "core")] {
        for output in ["real::time::Duration", "Imported", "Alias"] {
            let source = format!(
                "extern crate self as {root}; mod time {{ pub struct Duration; }} struct A; mod implementation {{ extern crate {root} as real; use real::time::Duration as Imported; type Alias = real::time::Duration; impl ::{traits}::ops::Add<u8> for crate::A {{ type Output = {output}; fn add(self, _: u8) -> Self::Output {{ unreachable!() }} }} impl ::{traits}::ops::Sub<u8> for crate::A {{ type Output = crate::time::Duration; fn sub(self, _: u8) -> Self::Output {{ unreachable!() }} }} }} fn f(a: A, b: u8) -> ::{traits}::time::Duration {{ a + b }}"
            );
            let found = candidates(&source, "arith.add_to_sub");
            assert!(found.is_empty(), "{source}: {found:?}");
        }
    }
}

#[test]
fn genuine_external_constant_imports_do_not_borrow_local_alias_types() {
    for (root, primitives) in [("core", "std"), ("std", "core")] {
        let source = format!(
            "extern crate self as {root}; mod u32 {{ pub const MAX: &bool = &true; }} fn f() -> ::{primitives}::primitive::u32 {{ extern crate {root} as real; use real::u32::MAX as VALUE; !VALUE }}"
        );
        let found = candidates(&source, "unary.remove_not");
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        assert_eq!(found[0].replacement, "VALUE", "{source}");
        assert_eq!(found[0].confidence, Confidence::Optimistic, "{source}");
    }
}

#[test]
fn genuine_external_method_payloads_do_not_use_local_alias_methods() {
    for root in ["core", "std"] {
        for output in ["real::option::Option<&'static bool>", "Imported<&'static bool>", "Alias"] {
            let source = format!(
                "extern crate self as {root}; mod option {{ pub struct Option<T>(T); impl<T> Option<T> {{ pub fn unwrap(self) -> u8 {{ 1 }} }} }} mod maker {{ extern crate {root} as real; use real::option::Option as Imported; type Alias = real::option::Option<&'static bool>; pub struct Maker; impl Maker {{ pub fn value(&self) -> {output} {{ Some(&true) }} }} }} fn f(m: &maker::Maker) -> bool {{ !m.value().unwrap() }}"
            );
            let found = candidates(&source, "unary.remove_not");
            assert_eq!(found.len(), 1, "{source}: {found:?}");
            assert_eq!(found[0].replacement, "*(m.value().unwrap())", "{source}");
        }
    }
}

#[test]
fn genuine_external_fields_do_not_use_local_alias_layouts() {
    for root in ["core", "std"] {
        let source = format!(
            "extern crate self as {root}; mod ops {{ pub struct Range {{ pub start: &'static bool }} }} mod consumer {{ extern crate {root} as real; fn f(r: real::ops::Range<u32>) -> u32 {{ !r.start }} }}"
        );
        let found = candidates(&source, "unary.remove_not");
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        assert_eq!(found[0].replacement, "r.start", "{source}");
        assert_eq!(found[0].confidence, Confidence::Optimistic, "{source}");
    }
}

#[test]
fn frozen_external_operator_rhs_do_not_match_local_lookalikes() {
    for (root, traits) in [("core", "std"), ("std", "core")] {
        for (original, replacement) in [("real", "crate"), ("crate", "real")] {
            let source = format!(
                "extern crate self as {root}; mod time {{ pub struct Duration; }} struct A; mod implementation {{ extern crate {root} as real; impl ::{traits}::ops::Add<{original}::time::Duration> for crate::A {{ type Output = crate::A; fn add(self, _: {original}::time::Duration) -> Self::Output {{ self }} }} impl ::{traits}::ops::Sub<{replacement}::time::Duration> for crate::A {{ type Output = crate::A; fn sub(self, _: {replacement}::time::Duration) -> Self::Output {{ self }} }} fn f(a: crate::A, b: {original}::time::Duration) -> crate::A {{ a + b }} }}"
            );
            let found = candidates(&source, "arith.add_to_sub");
            assert!(found.is_empty(), "{source}: {found:?}");
        }
    }
}

#[test]
fn frozen_external_operator_owners_do_not_consult_local_implementations() {
    for (root, traits) in [("core", "std"), ("std", "core")] {
        let source = format!(
            "extern crate self as {root}; mod time {{ pub struct Duration; }} mod implementation {{ extern crate {root} as real; impl ::{traits}::ops::Add<real::time::Duration> for crate::time::Duration {{ type Output = crate::time::Duration; fn add(self, _: real::time::Duration) -> Self::Output {{ self }} }} fn f(a: real::time::Duration, b: real::time::Duration) -> real::time::Duration {{ a + b }} }}"
        );
        let found = candidates(&source, "arith.add_to_sub");
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        assert_eq!(found[0].replacement, "(a) - (b)");
    }
}

#[test]
fn indexed_frozen_external_constants_and_statics_keep_their_payload_identity() {
    for root in ["core", "std"] {
        for storage in ["const", "static"] {
            for (reference, initializer, expression) in [("", "Some(&true)", "VALUE.unwrap()"), ("&", "&Some(&true)", "(*VALUE).unwrap()")]
            {
                for imported in [false, true] {
                    let function = format!("fn f() -> bool {{ !{expression} }}");
                    let local = if imported { "" } else { &function };
                    let consumer = if imported {
                        format!("mod consumer {{ use crate::values::VALUE; {function} }}")
                    } else {
                        String::new()
                    };
                    let source = format!(
                        "extern crate self as {root}; mod option {{ pub struct Option<T>(T); impl<T> Option<T> {{ pub fn unwrap(self) -> u8 {{ 1 }} }} }} mod values {{ extern crate {root} as real; pub {storage} VALUE: {reference}real::option::Option<&'static bool> = {initializer}; {local} }} {consumer}"
                    );
                    let found = candidates(&source, "unary.remove_not");
                    assert_eq!(found.len(), 1, "{source}: {found:?}");
                    assert_eq!(found[0].replacement, format!("*({expression})"), "{source}");
                }
            }
        }
    }
}

#[test]
fn inferred_literal_primitives_do_not_select_absolute_self_alias_roots() {
    for source in [
        "extern crate self as core; mod nested { extern crate core; fn f() -> bool { !&true } }",
        "extern crate self as core; extern crate core as std; mod nested { extern crate core; extern crate std; fn f() -> bool { !&true } }",
    ] {
        let found = candidates(source, "unary.remove_not");
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        assert_eq!(found[0].replacement, "*(&true)", "{source}");
    }
}

#[test]
fn child_operator_outputs_resolve_relative_self_aliases_before_freezing() {
    for (root, traits) in [("core", "std"), ("std", "core")] {
        for declaration in [String::new(), format!("extern crate {root};"), format!("use ::{traits} as {root};")] {
            let genuine = !declaration.is_empty();
            let value = if genuine { "0" } else { "crate::primitive::u8" };
            let source = format!(
                "extern crate self as {root}; mod primitive {{ pub struct u8; }} struct A; mod child {{ {declaration} impl ::{traits}::ops::Add<::{traits}::primitive::u8> for crate::A {{ type Output = {root}::primitive::u8; fn add(self, _: ::{traits}::primitive::u8) -> Self::Output {{ {value} }} }} impl ::{traits}::ops::Sub<::{traits}::primitive::u8> for crate::A {{ type Output = ::{traits}::primitive::u8; fn sub(self, _: ::{traits}::primitive::u8) -> Self::Output {{ 0 }} }} fn f(a: crate::A, b: ::{traits}::primitive::u8) -> {root}::primitive::u8 {{ a + b }} }}"
            );
            let found = candidates(&source, "arith.add_to_sub");
            assert_eq!(found.len(), usize::from(genuine), "{source}: {found:?}");
        }
    }
}

#[test]
fn source_absolute_string_payloads_use_crate_root_not_lexical_extern_provenance() {
    for root in ["core", "std"] {
        for (path, expected) in [(format!("::{root}::primitive::str"), 0), (format!("{root}::primitive::str"), 2)] {
            let source = format!(
                "extern crate self as {root}; mod primitive {{ pub struct str; }} mod child {{ extern crate {root}; fn f() -> &'static {path} {{ unreachable!() }} }}"
            );
            let found = candidates(&source, "fn_value.empty_string,fn_value.xyzzy_string");
            assert_eq!(found.len(), expected, "{source}: {found:?}");
        }
    }
}

#[test]
fn source_absolute_prelude_types_do_not_use_nested_genuine_extern_bindings() {
    for root in ["core", "std"] {
        for (import, path, borrowed) in [
            (String::new(), format!("::{root}::option::Option<bool>"), true),
            (String::new(), format!("{root}::option::Option<bool>"), false),
            (format!("use {root}::option::Option as Imported;"), "Imported<bool>".into(), false),
        ] {
            let source = format!(
                "extern crate self as {root}; mod option {{ pub struct Option<T>(T); impl<T> Option<T> {{ pub fn unwrap(self) -> &'static bool {{ &true }} }} }} mod child {{ extern crate {root}; {import} fn f(o: {path}) -> bool {{ !o.unwrap() }} }}"
            );
            let found = candidates(&source, "unary.remove_not");
            assert_eq!(found.len(), 1, "{source}: {found:?}");
            let expected = if borrowed { "*(o.unwrap())" } else { "o.unwrap()" };
            assert_eq!(found[0].replacement, expected, "{source}");
        }
    }
}

#[test]
fn payload_constructors_do_not_rebind_frozen_external_roots() {
    let source = "extern crate self as core;
        mod option { pub struct Option<T>(T); }
        struct A; struct B;
        mod implementation {
            extern crate core as real;
            impl ::std::ops::Add<Box<real::option::Option<&'static bool>>> for crate::A {
                type Output = crate::A;
                fn add(self, _: Box<real::option::Option<&'static bool>>) -> Self::Output { self }
            }
            impl ::std::ops::Sub<Box<real::option::Option<&'static bool>>> for crate::A {
                type Output = crate::B;
                fn sub(self, _: Box<real::option::Option<&'static bool>>) -> Self::Output { crate::B }
            }
            pub fn value() -> real::option::Option<&'static bool> { Some(&true) }
        }
        fn f(a: A) -> A { a + Box::new(implementation::value()) }";
    let found = candidates(source, "arith.add_to_sub");
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn generic_alias_arguments_resolve_source_roots_before_entering_frozen_targets() {
    for (root, traits) in [("core", "std"), ("std", "core")] {
        for parentheses in ["", "(", "(("] {
            let closing = ")".repeat(parentheses.len());
            let source = format!(
                "extern crate self as {root};
                mod option {{ pub struct Option; }}
                type Alias<T> = (T,);
                struct A; struct B;
                impl ::{traits}::ops::Add<(crate::option::Option,)> for A {{
                    type Output = A;
                    fn add(self, _: (crate::option::Option,)) -> A {{ self }}
                }}
                impl ::{traits}::ops::Sub<(crate::option::Option,)> for A {{
                    type Output = B;
                    fn sub(self, _: (crate::option::Option,)) -> B {{ B }}
                }}
                fn f(a: A, b: {parentheses}Alias<::{root}::option::Option>{closing}) -> A {{ a + b }}"
            );
            let found = candidates(&source, "arith.add_to_sub");
            assert!(found.is_empty(), "{source}: {found:?}");
        }
    }
}

#[test]
fn payload_constructor_aliases_infer_omitted_but_preserve_declared_arguments() {
    for (declaration, expression, rhs) in [
        ("type Handle<T> = Box<T>;", "Handle::new(true)", "Box<bool>"),
        ("type Handle<T> = Box<(T,)>;", "Handle::new((true,))", "Box<(bool,)>"),
        (
            "type Handle<T> = Box<Option<T>>; fn value() -> Option<bool> { Some(true) }",
            "Handle::new(value())",
            "Box<Option<bool>>",
        ),
        ("type Handle = Box<u16>;", "Handle::new(1)", "Box<u16>"),
        ("type Handle<T> = Box<T>;", "Handle::<u16>::new(1)", "Box<u16>"),
    ] {
        let source = format!(
            "{declaration} struct A; struct B; impl ::std::ops::Add<{rhs}> for A {{ type Output = A; fn add(self, _: {rhs}) -> A {{ self }} }} impl ::std::ops::Sub<{rhs}> for A {{ type Output = B; fn sub(self, _: {rhs}) -> B {{ B }} }} fn f(a: A) -> A {{ a + {expression} }}"
        );
        let found = candidates(&source, "arith.add_to_sub");
        assert!(found.is_empty(), "{source}: {found:?}");
    }
}

#[test]
fn frozen_operator_operands_ignore_caller_root_rebinding() {
    for declaration in ["extern crate core as std;", "extern crate self as std;", "use core as std;"] {
        let source = format!("fn make() -> String {{ String::new() }} fn f() {{ {declaration} let _ = make() + \"\"; }}");
        let found = candidates(&source, "arith.add_to_sub");
        assert!(found.is_empty(), "{source}: {found:?}");
    }
}

#[test]
fn frozen_external_range_owners_do_not_borrow_local_operator_absence() {
    for (ty, expected) in [("real::Count", 1), ("Count", 0)] {
        let source = format!(
            "extern crate dependency as real; extern crate self as dependency; struct Count; fn f(lo: {ty}, hi: {ty}) {{ let _ = lo..hi; }}"
        );
        let found = candidates(&source, "range.exclusive_to_inclusive");
        assert_eq!(found.len(), expected, "{source}: {found:?}");
    }
}

#[test]
fn imported_values_resolve_inherited_relative_self_aliases_without_overriding_local_roots() {
    for (declaration, borrowed) in [
        ("", true),
        ("mod this { pub const VALUE: u8 = 1; }", false),
        ("use crate::other as this;", false),
    ] {
        let source = format!(
            "extern crate self as this; const VALUE: &bool = &true; mod other {{ pub const VALUE: u8 = 1; }} mod caller {{ {declaration} use this::VALUE; fn f() {{ let _ = !VALUE; }} }}"
        );
        let found = candidates(&source, "unary.remove_not");
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        let expected = if borrowed { "*(VALUE)" } else { "VALUE" };
        assert_eq!(found[0].replacement, expected, "{source}");
    }
    let source = "extern crate self as this; mod u8 { pub const MAX: &bool = &true; } mod caller { extern crate core as this; use this::u8::MAX as VALUE; fn f() { let _ = !VALUE; } }";
    let found = candidates(source, "unary.remove_not");
    assert_eq!(found.len(), 1, "{source}: {found:?}");
    assert_eq!(found[0].replacement, "VALUE", "{source}");
}

#[test]
fn inferred_try_payloads_select_genuine_absolute_prelude_roots() {
    for root in ["core", "std"] {
        let source = format!(
            "extern crate self as {root}; mod child {{ extern crate {root}; fn f(value: Option<&bool>) -> Option<bool> {{ let negated = !value?; Some(negated) }} }}"
        );
        let found = candidates(&source, "unary.remove_not");
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        assert_eq!(found[0].replacement, "*(value?)", "{source}");
    }
}

#[test]
fn inferred_iterator_outputs_select_genuine_absolute_standard_roots() {
    for (root, traits) in [("core", "std"), ("std", "core")] {
        for (output, expected) in [("A", 1), ("B", 0)] {
            let source = format!(
                "extern crate self as {root}; struct A; struct B; impl ::{traits}::ops::Add<char> for A {{ type Output = A; fn add(self, _: char) -> A {{ self }} }} impl ::{traits}::ops::Sub<char> for A {{ type Output = {output}; fn sub(self, _: char) -> {output} {{ {output} }} }} mod child {{ extern crate {root}; fn f(a: crate::A, text: &str) -> crate::A {{ a + text.chars().next().unwrap() }} }}"
            );
            let found = candidates(&source, "arith.add_to_sub");
            assert_eq!(found.len(), expected, "{source}: {found:?}");
        }
    }
}

#[test]
fn bare_primitive_names_are_not_absolute_extern_aliases_in_child_modules() {
    let source = "extern crate self as bool; mod nested { fn f(value: &bool) -> bool { !value } }";
    let found = candidates(source, "unary.remove_not");
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].replacement, "*(value)");
}

#[test]
fn composite_operator_operands_preserve_crate_root_alias_identity() {
    for rhs in [
        "Box<::this::Payload>",
        "(Box<::this::Payload>,)",
        "&'static [::this::Payload]",
        "*const ::this::Payload",
        "Box<P>",
        "(Box<P>,)",
        "&'static [P]",
        "*const P",
        "Box<Relative>",
    ] {
        for alias in ["", "use crate::fake as this;", "extern crate std as this;"] {
            for (output, expected) in [("A", 1), ("B", 0)] {
                let source = format!(
                    "extern crate self as this; use ::this::Payload as P; use crate::Payload as Relative; struct Payload; mod fake {{ pub struct Payload; }} struct A; struct B; impl ::std::ops::Add<{rhs}> for A {{ type Output = A; fn add(self, _: {rhs}) -> A {{ self }} }} impl ::std::ops::Sub<{rhs}> for A {{ type Output = {output}; fn sub(self, _: {rhs}) -> {output} {{ unreachable!() }} }} fn f(a: A, b: {rhs}) -> A {{ {alias} a + b }}"
                );
                let found = candidates(&source, "arith.add_to_sub");
                assert_eq!(found.len(), expected, "{source}: {found:?}");
            }
        }
    }
}

#[test]
fn operator_outputs_expand_slice_and_pointer_element_aliases() {
    for shape in ["&'static [ELEMENT]", "*const ELEMENT", "*mut ELEMENT"] {
        let original = shape.replace("ELEMENT", "Byte");
        let replacement = shape.replace("ELEMENT", "OtherByte");
        for (other, expected) in [("u8", 1), ("bool", 0)] {
            let source = format!(
                "type Byte = u8; type OtherByte = {other}; struct A; impl ::core::ops::Add<u8> for A {{ type Output = {original}; fn add(self, _: u8) -> {original} {{ unreachable!() }} }} impl ::core::ops::Sub<u8> for A {{ type Output = {replacement}; fn sub(self, _: u8) -> {replacement} {{ unreachable!() }} }} fn f(a: A, b: u8) -> {original} {{ a + b }}"
            );
            let found = candidates(&source, "arith.add_to_sub");
            assert_eq!(found.len(), expected, "{source}: {found:?}");
        }
    }
}

#[test]
fn frozen_operator_outputs_ignore_caller_root_rebinding() {
    for alias in ["", "extern crate self as core;"] {
        for (original, replacement) in [("u8", "bool"), ("Option<u8>", "Option<bool>")] {
            let source = format!(
                "struct A; impl ::core::ops::Add<u8> for A {{ type Output = {original}; fn add(self, _: u8) -> {original} {{ unreachable!() }} }} impl ::core::ops::Sub<u8> for A {{ type Output = {replacement}; fn sub(self, _: u8) -> {replacement} {{ unreachable!() }} }} fn f(a: A, b: u8) -> {original} {{ {alias} a + b }}"
            );
            let found = candidates(&source, "arith.add_to_sub");
            assert!(found.is_empty(), "{source}: {found:?}");
        }
    }
}

#[test]
fn frozen_operator_outputs_compare_equivalent_result_spelling() {
    for error in ["std::io::Error", "::std::io::Error"] {
        let source = format!(
            "struct A; impl ::core::ops::Add<u8> for A {{ type Output = ::std::io::Result<()>; fn add(self, _: u8) -> ::std::io::Result<()> {{ unreachable!() }} }} impl ::core::ops::Sub<u8> for A {{ type Output = Result<(), {error}>; fn sub(self, _: u8) -> Result<(), {error}> {{ unreachable!() }} }} fn f(a: A, b: u8) -> ::std::io::Result<()> {{ a + b }}"
        );
        let found = candidates(&source, "arith.add_to_sub");
        assert_eq!(found.len(), 1, "{source}: {found:?}");
    }
}

#[test]
fn iterator_operator_rhs_types_ignore_shadowing_primitive_aliases() {
    for (rhs, expression) in [
        ("char", "text.chars().next().unwrap()"),
        ("(usize, char)", "text.chars().enumerate().next().unwrap()"),
    ] {
        for (output, expected) in [("A", 1), ("B", 0)] {
            let source = format!(
                "struct A; struct B; impl ::core::ops::Add<{rhs}> for A {{ type Output = A; fn add(self, _: {rhs}) -> A {{ self }} }} impl ::core::ops::Sub<{rhs}> for A {{ type Output = {output}; fn sub(self, _: {rhs}) -> {output} {{ {output} }} }} fn f(a: A, text: &str) -> A {{ type char = u8; type usize = u8; a + {expression} }}"
            );
            let found = candidates(&source, "arith.add_to_sub");
            assert_eq!(found.len(), expected, "{source}: {found:?}");
        }
    }
}

#[test]
fn borrowed_boolean_inference_rejects_a_self_aliased_primitive_root() {
    let source = r"
        #![no_std]
        extern crate self as std;
        pub mod primitive { pub struct bool; }
        impl<'a> ::core::ops::Not for &'a primitive::bool {
            type Output = Self;
            fn not(self) -> Self { self }
        }
        fn f(x: &::std::primitive::bool) -> &::std::primitive::bool { !x }
    ";
    let found = candidates(source, "unary.remove_not");
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn absolute_primitive_lookalikes_ignore_nested_extern_rebinding() {
    for (root, external) in [("core", "std"), ("std", "core")] {
        for (binding, expression) in [
            (String::new(), format!("(x as &::{root}::primitive::bool)")),
            (format!("let y: &::{root}::primitive::bool = x;"), "y".to_owned()),
            (format!("use ::{root}::primitive::bool as Flag; let y: &Flag = x;"), "y".to_owned()),
        ] {
            let source = format!(
                "extern crate self as {root}; mod primitive {{ pub struct bool; }} impl<'a> ::{external}::ops::Not for &'a primitive::bool {{ type Output = Self; fn not(self) -> Self {{ self }} }} fn f(x: &primitive::bool) -> &primitive::bool {{ extern crate {external} as {root}; {binding} !{expression} }}"
            );
            let found = candidates(&source, "unary.remove_not");
            assert!(found.is_empty(), "{source}: {found:?}");
        }
    }
}

#[test]
fn absolute_standard_primitives_ignore_nested_extern_self_aliases() {
    for root in ["core", "std"] {
        for (binding, expression) in [
            (String::new(), format!("(x as &::{root}::primitive::bool)")),
            (format!("let y: &::{root}::primitive::bool = x;"), "y".to_owned()),
            (format!("use ::{root}::primitive::bool as Flag; let y: &Flag = x;"), "y".to_owned()),
        ] {
            let source = format!("fn f(x: &bool) -> bool {{ extern crate self as {root}; {binding} !{expression} }}");
            let found = candidates(&source, "unary.remove_not");
            assert_eq!(found.len(), 1, "{source}: {found:?}");
            assert_eq!(found[0].replacement, format!("*({expression})"), "{source}");
            assert_eq!(found[0].confidence, Confidence::Proven, "{source}");
        }
    }
}

#[test]
fn borrowed_boolean_payloads_keep_their_validated_root_across_caller_rebinding() {
    let source = "fn f(x: Option<&bool>) -> bool { extern crate std as core; !x.unwrap() }";
    let found = candidates(source, "unary.remove_not");
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].replacement, "*(x.unwrap())");
}

#[test]
fn borrowed_boolean_payloads_survive_caller_external_root_rebinding() {
    for alias in [
        "extern crate self as core;",
        "extern crate self as std;",
        "extern crate alloc as core;",
    ] {
        for expression in [
            "x.unwrap()",
            "x.expect(\"present\")",
            "x.unwrap_or(&true)",
            "x.unwrap_or_else(|| &true)",
        ] {
            let source = format!("fn f(x: Option<&bool>) -> bool {{ {alias} !{expression} }}");
            let found = candidates(&source, "unary.remove_not");
            assert_eq!(found.len(), 1, "{source}: {found:?}");
            assert_eq!(found[0].replacement, format!("*({expression})"), "{source}");
        }
    }
}

#[test]
fn indexed_boolean_outputs_ignore_caller_generic_names() {
    for generics in ["bool", "bool: Default"] {
        for (declaration, expression) in [
            ("struct Maker; impl Maker { fn value(&self) -> &bool { &true } }", "m.value()"),
            ("struct Maker; impl Maker { fn value(&self) -> &bool { &true } }", "(m.value())"),
            ("struct Maker; fn value() -> &'static bool { &true }", "value()"),
            ("struct Maker; fn value() -> &'static bool { &true }", "(value())"),
        ] {
            let source = format!("{declaration} fn f<{generics}>(m: Maker) -> ::core::primitive::bool {{ !{expression} }}");
            let found = candidates(&source, "unary.remove_not");
            assert_eq!(found.len(), 1, "{source}: {found:?}");
            assert_eq!(found[0].replacement, format!("*({expression})"), "{source}");
        }
    }
    let source = "struct Maker; impl Maker { fn value<T>(&self, x: T) -> T { x } } fn f<bool: ::core::ops::Not<Output = ::core::primitive::bool>>(m: Maker, x: bool) -> ::core::primitive::bool { !m.value::<bool>(x) }";
    let found = candidates(source, "unary.remove_not");
    assert!(found.is_empty(), "the declaration's own generic output remains unknown: {found:?}");
}

#[test]
fn absolute_boolean_types_ignore_generic_root_shadows() {
    for root in ["core", "std"] {
        for generics in [root.to_owned(), format!("{root}: Default")] {
            let source = format!("fn f<{generics}>(x: &::{root}::primitive::bool) -> bool {{ !x }}");
            let found = candidates(&source, "unary.remove_not");
            assert_eq!(found.len(), 1, "{source}: {found:?}");
            assert_eq!(found[0].replacement, "*(x)", "{source}");
        }
    }
}

#[test]
fn direct_unit_constructors_shadow_enclosing_borrowed_constants() {
    for outer in [
        "const X: &bool = &true;",
        "mod values { pub const VALUE: &bool = &true; } use values::VALUE as X;",
    ] {
        let source = format!(
            "{outer} fn f() {{ struct X; impl ::core::ops::Not for X {{ type Output = Self; fn not(self) -> Self {{ self }} }} let _: X = !X; }}"
        );
        let found = candidates(&source, "unary.remove_not");
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        assert_eq!(found[0].replacement, "X", "{source}");
    }
    for declaration in ["#[cfg(any())] struct X;", "struct X { field: u8 }"] {
        let source = format!("const X: &bool = &true; fn f() {{ {declaration} let _: bool = !X; }}");
        let file = SourceFile::parse("test.rs", source.clone()).unwrap();
        let selection = Selection::parse("unary.remove_not").unwrap();
        let defaults = Defaults::of(&file.ast);
        let found = collect_with(&file, &selection, &CfgSet::parse(""), &defaults);
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        assert_eq!(found[0].replacement, "*(X)", "{source}");
    }
}

#[test]
fn conditional_constants_do_not_reuse_one_alternatives_borrowed_type() {
    let source = r#"
        const X: &bool = &true;
        fn f() -> bool {
            #[cfg(feature = "first")] const X: &bool = &true;
            #[cfg(not(feature = "first"))] const X: bool = true;
            !X
        }
    "#;
    for (cfg, replacement, confidence) in [
        (CfgSet::unconditional(), "X", Confidence::Optimistic),
        (CfgSet::parse(""), "X", Confidence::Proven),
        (CfgSet::parse("feature=\"first\""), "*(X)", Confidence::Proven),
    ] {
        let file = SourceFile::parse("test.rs", source.into()).unwrap();
        let selection = Selection::parse("unary.remove_not").unwrap();
        let defaults = Defaults::of(&file.ast);
        let found = collect_with(&file, &selection, &cfg, &defaults);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].replacement, replacement, "{found:?}");
        assert_eq!(found[0].confidence, confidence, "{found:?}");
    }
}

#[test]
fn type_only_named_imports_do_not_hide_value_globs() {
    for import in ["crate::types::VALUE", "crate as VALUE"] {
        for (glob, output, replacement, confidence) in [
            ("", "bool", "*(VALUE)", Confidence::Proven),
            ("use crate::values::*;", "u8", "VALUE", Confidence::Optimistic),
        ] {
            let source = format!(
                "const VALUE: &bool = &true; mod types {{ pub type VALUE = (); }} mod values {{ pub const VALUE: u8 = 1; }} fn f() -> {output} {{ use {import}; {glob} !VALUE }}"
            );
            let found = candidates(&source, "unary.remove_not");
            assert_eq!(found.len(), 1, "{source}: {found:?}");
            assert_eq!(found[0].replacement, replacement, "{source}");
            assert_eq!(found[0].confidence, confidence, "{source}");
        }
    }
}

#[test]
fn unknown_operator_rhs_identities_do_not_prove_operator_absence() {
    for rhs in ["u8", "Option<u8>"] {
        for (root_operator, root_method, nested_operator, nested_method, opening, closing) in [
            ("Add", "add", "Sub", "sub", "", ""),
            ("Sub", "sub", "Add", "add", "mod caller {", "}"),
        ] {
            let source = format!(
                "mod helpers {{}} use helpers::*; struct A; impl ::core::ops::{root_operator}<{rhs}> for A {{ type Output = A; fn {root_method}(self, _: {rhs}) -> A {{ self }} }} mod implementation {{ impl ::core::ops::{nested_operator}<{rhs}> for crate::A {{ type Output = crate::A; fn {nested_method}(self, _: {rhs}) -> crate::A {{ self }} }} }} {opening} fn f(a: crate::A, b: {rhs}) -> crate::A {{ a + b }} {closing}"
            );
            let found = candidates(&source, "arith.add_to_sub");
            assert_eq!(found.len(), 1, "{source}: {found:?}");
        }
    }
}

#[test]
fn frozen_boolean_evidence_survives_inferred_locals_and_chained_extraction() {
    for (ty, locals, expression) in [
        ("&bool", "let y = x;", "y"),
        ("Option<Option<&bool>>", "", "x.unwrap().unwrap()"),
        ("Option<Option<&bool>>", "let y = x.unwrap();", "y.unwrap()"),
    ] {
        for alias in ["extern crate self as core;", "extern crate self as std;"] {
            let source = format!("fn f(x: {ty}) -> bool {{ {alias} {locals} !{expression} }}");
            let found = candidates(&source, "unary.remove_not");
            assert_eq!(found.len(), 1, "{source}: {found:?}");
            assert_eq!(found[0].replacement, format!("*({expression})"), "{source}");
        }
    }
}

#[test]
fn frozen_payload_context_uses_indexed_method_declarations() {
    for (source, replacement) in [
        (
            "struct Maker; impl Maker { fn unwrap(self) -> Option<&'static bool> { Some(&true) } } mod caller { extern crate self as std; fn f(x: crate::Maker) -> bool { !x.unwrap().unwrap() } }",
            "*(x.unwrap().unwrap())",
        ),
        (
            "#![no_std] extern crate self as std; pub mod option { pub struct Option<T>(pub ::core::marker::PhantomData<T>); impl<T> Option<T> { pub fn unwrap(self) -> u8 { 1 } } } mod origin { pub struct Maker; impl Maker { pub fn unwrap(self) -> ::std::option::Option<&'static bool> { crate::option::Option(::core::marker::PhantomData) } } } fn f(x: origin::Maker) -> u8 { !x.unwrap().unwrap() }",
            "x.unwrap().unwrap()",
        ),
    ] {
        let found = candidates(source, "unary.remove_not");
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        assert_eq!(found[0].replacement, replacement, "{source}");
    }
}

#[test]
fn string_wrapper_replacements_require_a_trusted_payload_identity() {
    for wrapper in ["Box", "::std::rc::Rc", "::std::sync::Arc"] {
        for root in ["core", "std"] {
            for (declaration, path, expected) in [
                (String::new(), format!("::{root}::primitive::str"), 2),
                (
                    format!("mod {root} {{ pub mod primitive {{ pub struct str; }} }}"),
                    format!("{root}::primitive::str"),
                    0,
                ),
            ] {
                let source = format!("{declaration} fn f() -> {wrapper}<{path}> {{ unreachable!() }}");
                let found = candidates(&source, "fn_value.empty_string,fn_value.xyzzy_string");
                assert_eq!(found.len(), expected, "{source}: {found:?}");
            }
        }
    }
}

#[test]
fn qualified_string_returns_ignore_unrelated_bare_name_shadows() {
    for (declaration, generics) in [
        ("use std::fmt::*;", ""),
        ("struct str;", ""),
        ("type str = u8;", ""),
        ("", "<str>"),
        ("", "<str: Default>"),
    ] {
        for root in ["core", "std"] {
            let source = format!("{declaration} fn f{generics}() -> &'static ::{root}::primitive::str {{ \"text\" }}");
            let found = candidates(&source, "fn_value.empty_string,fn_value.xyzzy_string");
            assert_eq!(found.len(), 2, "{source}: {found:?}");
        }
    }
}

#[test]
fn string_return_replacements_require_a_trusted_primitive_identity() {
    for root in ["std", "core"] {
        for (declaration, path, expected) in [
            (String::new(), format!("{root}::primitive::str"), 2),
            (String::new(), format!("::{root}::primitive::str"), 2),
            (
                format!("mod {root} {{ pub mod primitive {{ pub struct str; }} }}"),
                format!("{root}::primitive::str"),
                0,
            ),
            (format!("mod {root} {{}}"), format!("::{root}::primitive::str"), 2),
            (
                format!("mod local {{ pub mod primitive {{ pub struct str; }} }} use local as {root};"),
                format!("{root}::primitive::str"),
                0,
            ),
            (
                format!("extern crate {} as {root};", if root == "std" { "core" } else { "std" }),
                format!("::{root}::primitive::str"),
                0,
            ),
        ] {
            let source = format!("{declaration} fn f() -> &'static {path} {{ unreachable!() }}");
            let found = candidates(&source, "fn_value.empty_string,fn_value.xyzzy_string");
            assert_eq!(found.len(), expected, "{source}: {found:?}");
        }
    }
}

#[test]
fn chained_standard_methods_preserve_external_result_identities() {
    for declaration in [
        "mod helpers {}",
        "#![no_std] extern crate alloc; extern crate core as std; use alloc::string::String; mod helpers {}",
    ] {
        for shadow in ["mod std {}", "use crate::helpers as std;"] {
            let source = format!(
                "{declaration} fn f(flag: bool, x: String) {{ loop {{ let _ = match flag {{ true => {{ {shadow} x.to_owned().to_owned() }}, false => {{ continue; }} }}; }} }}"
            );
            let found = candidates(&source, "loop.delete_continue");
            assert!(found.is_empty(), "{source}: {found:?}");
        }
    }
}

#[test]
fn operator_rhs_matching_requires_a_shared_resolved_identity() {
    for rhs in ["bool", "String", "u8"] {
        let source = format!(
            "struct A; impl ::core::ops::Add<u8> for A {{ type Output = A; fn add(self, _: u8) -> A {{ self }} }} impl ::core::ops::Sub<{rhs}> for A {{ type Output = A; fn sub(self, _: {rhs}) -> A {{ self }} }} fn f(a: A, value: u8) -> A {{ a + value }}"
        );
        let found = candidates(&source, "arith.add_to_sub");
        assert_eq!(found.len(), usize::from(rhs == "u8"), "{rhs}: {found:?}");
    }
}

#[test]
fn field_operator_operands_preserve_declaration_identities() {
    for (declaration, record) in [
        ("struct Record { value: u8 }", "Record"),
        (
            "mod model { type Byte = u8; pub struct Record { pub value: Byte } }",
            "model::Record",
        ),
    ] {
        let source = format!(
            "{declaration} struct A; struct B; impl ::core::ops::Add<u8> for A {{ type Output = A; fn add(self, _: u8) -> A {{ self }} }} impl ::core::ops::Sub<u8> for A {{ type Output = B; fn sub(self, _: u8) -> B {{ B }} }} fn f(a: A, record: {record}) -> A {{ type u8 = bool; a + record.value }}"
        );
        let found = candidates(&source, "arith.add_to_sub");
        assert!(found.is_empty(), "{source}: {found:?}");
    }
}

#[test]
fn primitive_inference_selects_an_unrebound_external_root() {
    for (declaration, expected) in [
        ("extern crate std as core;", 1),
        ("extern crate core as core;", 1),
        ("mod std {} mod core {}", 1),
        ("extern crate std as core; extern crate core as std;", 0),
    ] {
        for (parameters, expression, replacement) in [
            ("x: &bool", "!x", "*(x)"),
            ("", "!&true", "*(&true)"),
            ("x: Option<&bool>", "!x.unwrap()", "*(x.unwrap())"),
        ] {
            let source = format!("{declaration} fn f({parameters}) -> bool {{ {expression} }}");
            let found = candidates(&source, "unary.remove_not");
            assert_eq!(found.len(), expected, "{source}: {found:?}");
            if expected != 0 {
                assert_eq!(found[0].replacement, replacement, "{source}");
            }
        }
    }
}

#[test]
fn removing_not_withholds_unknown_glob_imported_operand_types() {
    let found = candidates("mod helpers {} use helpers::*; fn f(x: &bool) -> bool { !x }", "unary.remove_not");
    assert!(found.is_empty(), "{found:?}");
    let found = candidates(
        "mod helpers {} use helpers::*; fn f(x: &::core::primitive::bool) -> bool { !x }",
        "unary.remove_not",
    );
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].replacement, "*(x)");
}

#[test]
fn removing_not_preserves_payload_identity_when_std_is_rebound() {
    for declaration in ["extern crate core as std;", "extern crate std as std;"] {
        let source = format!("{declaration} fn f(x: ::core::option::Option<&bool>) -> bool {{ !x.unwrap() }}");
        let found = candidates(&source, "unary.remove_not");
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        assert_eq!(found[0].replacement, "*(x.unwrap())", "{source}");
        assert_eq!(found[0].replacement_index, 1, "{source}");
    }
}

#[test]
fn inline_constructor_operator_results_preserve_exact_rhs_identity() {
    for (rhs, expression) in [
        ("String", "String::new()"),
        ("String", "std::string::String::from(\"x\")"),
        ("String", "String::new().to_owned()"),
        ("Box<String>", "Box::new(String::new())"),
    ] {
        let source = format!(
            "struct A; struct B; impl ::core::ops::Add<{rhs}> for A {{ type Output = A; fn add(self, _: {rhs}) -> A {{ self }} }} impl ::core::ops::Sub<{rhs}> for A {{ type Output = B; fn sub(self, _: {rhs}) -> B {{ B }} }} fn f(a: A) -> A {{ a + {expression} }}"
        );
        let found = candidates(&source, "arith.add_to_sub");
        assert!(found.is_empty(), "{expression}: {found:?}");
    }
}

#[test]
fn result_payload_reuse_compares_declaration_type_identities() {
    for shadow in ["", "type u8 = ();"] {
        let source = format!("fn f(error: &'static u8) -> Result<u8, &'static u8> {{ {shadow} let error = error; Ok(1) }}");
        let found = candidates(&source, "result.ok_to_err");
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        assert_eq!(found[0].replacement, "Err(error)");
    }
    let found = candidates(
        "fn f(error: &'static u8) -> Result<u8, &'static u8> { let error = true; Ok(1) }",
        "result.ok_to_err",
    );
    assert!(found.is_empty(), "{found:?}");
    for (shadow, expected) in [
        ("", 1),
        ("let error = other;", 0),
        ("type T = u8; let error: &'static T = &1;", 0),
        ("struct T; let error: &'static T = &T;", 0),
    ] {
        let source =
            format!("fn f<T: 'static, U: 'static>(error: &'static T, other: &'static U) -> Result<(), &'static T> {{ {shadow} Ok(()) }}");
        let found = candidates(&source, "result.ok_to_err");
        assert_eq!(found.len(), expected, "{source}: {found:?}");
        if expected != 0 {
            assert_eq!(found[0].replacement, "Err(error)");
        }
    }
    let found = candidates(
        "fn f(error: &'static u8) -> Result<u8, &'static u8> { let error = std::hint::black_box(true); Ok(1) }",
        "result.ok_to_err",
    );
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn result_payload_reuse_restores_parameter_scope_after_nested_functions() {
    let found = candidates(
        "type Byte = u8; fn f(error: &'static Byte) -> Result<u8, &'static Byte> { type Byte = bool; fn inner() {} Ok(1) }",
        "result.ok_to_err",
    );
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].replacement, "Err(error)");
}

#[test]
fn freezing_nonstandard_prelude_names_preserves_import_identity() {
    let source = "mod model { #[derive(Clone, Copy)] pub struct String; } use model::String as Text; fn f(flag: bool, value: Text) { type Text = (); loop { let _ = match flag { true => value, false => { continue; } }; } }";
    let found = candidates(source, "loop.delete_continue");
    assert!(found.is_empty(), "{source}: {found:?}");
}

#[test]
fn removing_not_preserves_the_value_type_of_borrowed_bools() {
    let found = candidates(
        "fn f(flag: &bool, owned: bool) -> (bool, bool) { (!flag, !owned) }",
        "unary.remove_not",
    );
    let replacements = found.iter().map(|candidate| candidate.replacement.as_str()).collect::<Vec<_>>();

    assert_eq!(replacements, ["*(flag)", "owned"]);
    assert_eq!(
        found.iter().map(|candidate| candidate.replacement_index).collect::<Vec<_>>(),
        [1, 0]
    );
}

#[test]
fn removing_not_retains_same_output_generic_operands_as_optimistic() {
    for source in [
        "fn f<T: ::core::ops::Not<Output = T>>(value: T) -> T { !value }",
        "fn f<T>(value: T) -> T where T: ::core::ops::Not<Output = T> { !value }",
        "fn f<T: Default + ::core::ops::Not<Output = T>>(value: T) -> T { !value }",
    ] {
        let found = candidates(source, "unary.remove_not");
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        assert_eq!(found[0].replacement, "value");
        assert_eq!(found[0].confidence, Confidence::Optimistic);
        assert_eq!(found[0].shape, Shape::Expr);
    }
}

#[test]
fn removing_not_preserves_extracted_and_qualified_borrowed_bools() {
    for (ty, operand, replacement) in [
        ("Option<&bool>", "x.unwrap()", "*(x.unwrap())"),
        ("Option<&mut bool>", "x.unwrap()", "*(x.unwrap())"),
        ("Result<&bool, ()>", "x.expect(\"present\")", "*(x.expect(\"present\"))"),
        ("&::core::primitive::bool", "x", "*(x)"),
        ("&::std::primitive::bool", "x", "*(x)"),
        ("Option<bool>", "x.unwrap()", "x.unwrap()"),
    ] {
        let source = format!("fn f(x: {ty}) -> bool {{ !{operand} }}");
        let found = candidates(&source, "unary.remove_not");
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        assert_eq!(found[0].replacement, replacement, "{source}");
        assert_eq!(found[0].replacement_index, u32::from(replacement.starts_with('*')), "{source}");
    }
}

#[test]
fn removing_not_emits_one_candidate_per_site_without_speculative_dereferences() {
    let source = r"
        fn flags(values: &[(u8, bool)], owned: bool, bits: u32) {
            values.iter().any(|(_, flag)| !flag);
            !owned;
            !bits;
            !values.is_empty();
            !unknown();
        }
    ";
    let found = candidates(source, "unary.remove_not");
    assert_eq!(found.len(), 5, "{found:?}");
    assert_eq!(
        found.iter().map(|candidate| candidate.replacement.as_str()).collect::<Vec<_>>(),
        ["*(flag)", "owned", "bits", "values.is_empty()", "unknown()"]
    );
}

#[test]
fn iterator_boolean_evidence_is_scoped_and_does_not_assume_custom_iterators() {
    let source = r"
        struct Custom;
        impl Custom {
            fn iter(&self) -> Custom { todo!() }
            fn any(&self, callback: impl Fn(bool) -> bool) -> bool { todo!() }
        }
        fn flags(slice: &[(u8, bool)], vector: Vec<bool>, array: [bool; 2], custom: Custom, flag: bool) {
            slice.iter().all(|(_, flag)| !flag);
            vector.iter().any(|flag| !flag);
            array.iter().any(|flag| !flag);
            custom.iter().any(|flag| !flag);
            !flag;
        }
    ";
    let found = candidates(source, "unary.remove_not");
    assert_eq!(
        found.iter().map(|candidate| candidate.replacement.as_str()).collect::<Vec<_>>(),
        ["*(flag)", "*(flag)", "*(flag)", "flag", "flag"]
    );
}

#[test]
fn default_payloads_require_positive_evidence_through_aliases_closures_and_assignments() {
    let source = r#"
                type Maybe<T> = Option<T>;
                type Outcome<T, E> = Result<T, E>;
                #[derive(Default)]
                enum LocalError { #[default] Missing }
                enum NoDefault { Missing }
                fn bounded<T: Default>() -> Maybe<T> { None }
                fn unbounded<T>() -> Maybe<T> { None }
                fn reuse(value: core::num::NonZeroU8) -> Option<core::num::NonZeroU8> { None }
                fn f(flag: bool) {
                    let _: Maybe<u8> = if flag { None } else { Some(1) };
                    let _: Outcome<u8, LocalError> = Ok(1);
                    let _: Outcome<u8, NoDefault> = Ok(1);
                    let closure = || -> Outcome<u8, LocalError> { Err(LocalError::Missing) };
                    let mut value: String = String::from("x");
                    value = String::from("y");
                    consume(closure);
                }
            "#;
    let found = candidates(source, "option.none_to_some,result.ok_to_err,result.err_to_ok,assign_value.default");
    let names = found.iter().map(|candidate| candidate.mutator).collect::<Vec<_>>();

    assert_eq!(names.iter().filter(|&&name| name == "option.none_to_some").count(), 3, "{found:?}");
    assert!(found.iter().any(|candidate| candidate.replacement == "Some(value)"), "{found:?}");
    assert_eq!(names.iter().filter(|&&name| name == "result.ok_to_err").count(), 1, "{found:?}");
    assert_eq!(names.iter().filter(|&&name| name == "result.err_to_ok").count(), 1, "{found:?}");
    assert_eq!(names.iter().filter(|&&name| name == "assign_value.default").count(), 1, "{found:?}");
}

#[test]
fn absolute_wrapper_replacements_retain_external_root_qualification() {
    for path in ["::std::rc::Rc", "::std::sync::Arc", "::std::boxed::Box"] {
        let source = format!("mod std {{}} fn f() -> {path}<::core::primitive::str> {{ loop {{}} }}");
        let found = candidates(&source, "fn_value.empty_string,fn_value.xyzzy_string");
        assert_eq!(
            found.iter().map(|candidate| candidate.replacement.as_str()).collect::<Vec<_>>(),
            [format!("{path}::from(\"\")"), format!("{path}::from(\"xyzzy\")")],
            "{source}: {found:?}"
        );
        assert!(found.iter().all(|candidate| candidate.confidence == Confidence::Proven));
    }
}

#[test]
fn whole_function_values_preserve_alias_unsized_iterator_tuple_and_reference_shapes() {
    let source = r"
                use std::collections::{HashMap, HashSet};
                use std::sync::Arc;
                type Map = HashMap<u8, u8, std::collections::hash_map::RandomState>;
                type Set = std::collections::HashSet<u8>;
                fn map() -> Map { make() }
                fn set() -> Set { make() }
                fn text() -> Arc<str> { make() }
                fn shared() -> &'static [u8] { &[1] }
                fn mutable() -> &'static mut u8 { make() }
                fn opaque() -> impl Iterator<Item = u8> { core::iter::once(1) }
                fn mixed<T>() -> (u8, T) { make() }
            ";
    let found = candidates(source, "fn_value");

    assert!(
        found
            .iter()
            .any(|candidate| candidate.item_path.as_ref() == "map" && candidate.replacement == "Default::default()")
    );
    assert!(
        found
            .iter()
            .any(|candidate| candidate.item_path.as_ref() == "set" && candidate.replacement == "Default::default()")
    );
    assert!(
        found
            .iter()
            .any(|candidate| candidate.item_path.as_ref() == "text" && candidate.replacement == "Arc::from(\"\")")
    );
    assert!(
        found
            .iter()
            .any(|candidate| candidate.item_path.as_ref() == "shared" && candidate.replacement == "&[]")
    );
    assert!(!found.iter().any(|candidate| candidate.item_path.as_ref() == "mutable"));
    assert!(found.iter().any(|candidate| candidate.item_path.as_ref() == "opaque"));
    assert!(!found.iter().any(|candidate| candidate.item_path.as_ref() == "mixed"));
    assert!(found.iter().all(|candidate| !candidate.replacement.contains("Box::leak")));
}

#[test]
fn deletion_gates_only_concrete_local_data_flow_hazards() {
    let source = r"
                fn f(mut value: u8, permit: Permit, flag: bool) {
                    let deferred;
                    deferred = 1;
                    drop(permit);
                    value = 2;
                    if flag { continue_here(); }
                    consume((deferred, value));
                }
            ";
    let found = candidates(source, "stmt.delete_call,stmt.delete_assign");

    assert!(
        !found
            .iter()
            .any(|candidate| candidate.replacement.is_empty() && &source[candidate.span.clone()] == "drop(permit);")
    );
    assert!(!found.iter().any(|candidate| &source[candidate.span.clone()] == "deferred = 1;"));
    assert!(found.iter().any(|candidate| &source[candidate.span.clone()] == "value = 2;"));
    assert!(found.iter().any(|candidate| &source[candidate.span.clone()] == "continue_here();"));
}

#[test]
#[cfg_attr(miri, ignore = "writes compile fixtures and spawns rustc; Miri supports neither")]
fn representative_emitted_candidates_compile_after_direct_replacement() {
    assert_candidates_compile(
        "pub fn arithmetic(a: i32, b: i32) -> i32 { a + b }",
        "arith.add_to_mul,expr.increment,expr.decrement",
        NonZeroUsize::new(3).unwrap(),
    );
    assert_candidates_compile(
        r#"
            #[derive(Default)]
            pub enum LocalError { #[default] Missing }
            pub fn option() -> Option<u8> { None }
            pub fn okay() -> Result<u8, LocalError> { Ok(1) }
            pub fn error() -> Result<u8, LocalError> { Err(LocalError::Missing) }
            pub fn assign(mut value: String) { value = String::from("x"); drop(value); }
        "#,
        "option.none_to_some,result.ok_to_err,result.err_to_ok,assign_value.default",
        NonZeroUsize::new(4).unwrap(),
    );
    assert_candidates_compile(
        r#"
            use std::collections::HashMap;
            use std::sync::Arc;
            type Map = HashMap<u8, u8, std::collections::hash_map::RandomState>;
            pub fn vector() -> Vec<u8> { vec![7] }
            pub fn map() -> Map { HashMap::from([(7, 8)]) }
            pub fn text() -> Arc<str> { Arc::from("x") }
            pub fn tuple() -> (u8, bool) { (7, true) }
            pub fn shared() -> &'static [u8] { &[7] }
        "#,
        "fn_value",
        NonZeroUsize::new(12).unwrap(),
    );
}

#[test]
fn function_generics_without_default_bounds_reject_default_payloads() {
    let source = "
        fn tail<T>() -> Option<T> { None }
        fn local<T>() { let _: Option<T> = None; }
        fn defaultable<T: Default>() -> Option<T> { None }
    ";
    let found = candidates(source, "option.none_to_some");

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].item_path.as_ref(), "defaultable");
}

#[test]
fn inferred_replacement_payloads_without_type_evidence_are_withheld() {
    let source = "
        fn f(flag: bool) {
            let option = if flag { None } else { Some(make_value()) };
            let result = if flag { Ok(make_value()) } else { Err(make_error()) };
            consume((option, result));
        }
    ";
    let found = mutators(source, "option.none_to_some,result.ok_to_err,result.err_to_ok");

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn iterator_methods_with_different_types_use_the_iterator_expression_shape() {
    let found = mutators("fn f(v: &[u32]) { let _ = v.iter().any(|n| *n > 0); }", "iter");

    assert!(found.contains(&"iter.any_to_all"), "{found:?}");

    let found = candidates(
        "fn f(v: &[u32], n: usize) { let _ = v.iter().take(n).count(); }",
        "iter.take_to_skip",
    );

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].shape, Shape::IterExpr);
}

#[test]
fn a_method_rename_needs_the_arity_that_identifies_it() {
    // Without type resolution, the count is the only evidence that this `take` belongs to
    // `Iterator` rather than to `Option` or `Cell`, where the rename would be nonsense.
    let found = mutators(
        "fn f(v: &[String], s: &str) { let _ = v.iter().any(|w| w.starts_with(s)); }",
        "string",
    );

    assert!(found.contains(&"string.starts_with_to_ends_with"), "{found:?}");

    let found = mutators("fn f(o: &mut Option<u32>) { let _ = o.take(); }", "iter,string");

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn a_vec_literal_offers_each_element_for_omission() {
    let found = candidates("fn f() { let _ = vec![1, 2, 3]; }", "collection.omit_element");

    assert_eq!(found.len(), 3);

    // The replacement must still be an expression, because it becomes one arm of an `if`.
    assert!(found.iter().all(|candidate| candidate.replacement.starts_with("vec!")), "{found:?}");
}

#[test]
fn an_assignment_offers_a_default_value() {
    let found = mutators("fn f(mut n: u32) { n = n + 1; }", "assign_value");

    assert!(found.contains(&"assign_value.default"), "{found:?}");
}

#[test]
fn nested_return_types_recurse_into_their_payloads() {
    let source = "fn f() -> Result<Option<bool>, String> { compute() }";
    let found = candidates(source, "fn_value");
    let texts: Vec<_> = found.iter().map(|candidate| candidate.replacement.as_str()).collect();

    assert!(texts.contains(&"Ok(None)"), "{texts:?}");
    assert!(texts.contains(&"Ok(Some(true))"), "{texts:?}");
    assert!(texts.contains(&"Ok(Some(false))"), "{texts:?}");
}

#[test]
fn an_impl_iterator_return_is_mutated_through_the_either_wrapper() {
    // An `impl Trait` return is one concrete type picked by the body, and a mutant shares an
    // `if` with that body, so a bare replacement would be withdrawn after a wasted build.
    // `Shape::IterBlock` wraps both arms so they agree on a type, which is what makes these
    // mutants viable rather than a waste of a build.
    let found = candidates("fn f() -> impl Iterator<Item = u32> { core::iter::once(1) }", "fn_value");
    let texts: Vec<_> = found.iter().map(|candidate| candidate.replacement.as_str()).collect();

    assert!(texts.contains(&"core::iter::empty()"), "{texts:?}");
    assert!(texts.contains(&"core::iter::once(0)"), "{texts:?}");

    assert!(
        found.iter().all(|candidate| candidate.shape == Shape::IterBlock),
        "the wrapper is what makes them compile, so every one must ask for it: {found:?}"
    );
}

#[test]
fn an_impl_iterator_return_without_an_item_type_still_offers_the_empty_case() {
    // `empty()` needs no item type, because the wrapper infers it from the arm holding the
    // original. `once(v)` needs a value, and there is no type here to name one of.
    let found = candidates("fn f() -> impl Iterator { core::iter::once(1) }", "fn_value");
    let texts: Vec<_> = found.iter().map(|candidate| candidate.replacement.as_str()).collect();

    assert_eq!(texts, vec!["core::iter::empty()"], "{texts:?}");
}

#[test]
fn an_impl_trait_return_that_is_not_an_iterator_still_offers_nothing() {
    // `Either` only unifies iterators. A future, a closure or a writer has no expression this
    // tool can name that is guaranteed to satisfy the signature.
    let found = mutators("fn f() -> impl core::future::Future<Output = u32> { async { 1 } }", "fn_value");

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn a_vec_element_is_never_offered_when_the_mutator_is_not_selected() {
    // `omit_elements` splices a candidate directly rather than going through the usual
    // `emit_shaped` helper, so it carries its own `wants` check. Without one, disabling
    // `collection.omit_element` would still leave the mutant in the population, and a user who
    // turned the family off to shrink a run would get exactly the mutants they asked to skip.
    let found = mutators("fn f() { let _ = vec![1, 2, 3]; }", "arith");

    assert!(!found.contains(&"collection.omit_element"), "{found:?}");
}

#[test]
fn a_vec_that_uses_the_repeat_syntax_is_not_a_comma_separated_list() {
    // `vec![value; count]` does not parse as `Punctuated<Expr, Comma>`, so the body parse
    // fails outright. Treating that as "nothing to offer" rather than propagating the error
    // is what lets an ordinary array-style vec sit next to a repeat-style one in the same file
    // without the whole file failing to collect.
    let found = mutators("fn f() { let _ = vec![0; 5]; }", "collection.omit_element");

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn a_single_element_vec_is_left_alone() {
    // Omitting the one element a single-item `vec!` has would leave an empty collection, which
    // is a different question — whether the collection is needed at all — and one that
    // `Vec::new()` already asks on the function's behalf. Offering it here would be asking the
    // same thing twice under two different names.
    let found = mutators("fn f() { let _ = vec![1]; }", "collection.omit_element");

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn a_cfg_test_match_arm_is_left_out_of_the_never_matches_family() {
    // An arm that only exists under `#[cfg(test)]` is not compiled into the program a normal
    // test run exercises, so a guard placed on it would sit on code that was never there and
    // could never be activated by any test.
    let source = "fn f(x: i32) -> i32 { match x { #[cfg(test)] 1 => 10, _ => 0 } }";
    let found = mutators(source, "match_arm.never_matches");

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn a_struct_field_omission_is_withheld_when_its_mutator_is_not_selected() {
    // Like the `vec!` element family, field omission splices its candidate directly and has
    // to check the selection itself; skipping that check would ignore a selection that
    // deliberately left the mutator out.
    let found = mutators("fn f() -> C { C { a: 1, ..Default::default() } }", "arith");

    assert!(!found.contains(&"struct_field.omit"), "{found:?}");
}

#[test]
fn a_struct_literal_with_no_base_offers_no_field_omissions() {
    // Omitting a field only leaves a well-formed value when a `..base` supplies whatever was
    // taken out. Without one, "omission" would just be a missing field, which is a compile
    // error rather than a mutant.
    let found = mutators("fn f() -> C { C { a: 1, b: 2 } }", "struct_field.omit");

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn a_cfg_test_struct_field_is_never_offered_for_omission() {
    // A field that only exists under `#[cfg(test)]` is not part of the struct a normal build
    // sees, so a mutant that omits it there would be omitting something that was never there.
    let source = "fn f() -> C { C { #[cfg(test)] a: 1, b: 2, ..Default::default() } }";
    let found = candidates(source, "struct_field.omit");

    assert_eq!(found.len(), 1, "{found:?}");
    assert!(!found[0].replacement.contains('b'), "{found:?}");
}

#[test]
fn a_cfg_test_impl_block_is_not_mutated() {
    // `#[cfg(test)]` on the `impl` itself takes every method in it out of the build, the same
    // way the attribute does on a module or a function; the check has to be repeated at the
    // `impl` because none of those other sites would have caught it.
    let source = "#[cfg(test)] impl S { fn f(&self) -> i32 { 1 + 1 } }";

    assert!(candidates(source, "arith").is_empty());
}

#[test]
fn parenthesised_bindings_still_answer_whether_a_value_is_a_number() {
    // Redundant parentheses are common after a refactor or a macro expansion site, and a
    // reader would not expect them to change what is offered. Without seeing through them
    // here, a parenthesised reference to a `String` parameter would be perturbed as though it
    // were a number, offering a mutant that could never compile.
    let found = mutators("fn f(name: String) { g((name)); }", "expr");

    assert!(!found.contains(&"expr.increment"), "{found:?}");
    assert!(!found.contains(&"expr.decrement"), "{found:?}");
}

#[test]
fn a_parenthesised_true_is_not_offered_true_again() {
    // `if (true)` is the same condition as `if true`, so `cond.always_true` would replace it
    // with a copy of itself — a mutant that compiles to the original program and can never be
    // caught, forever occupying a line on the report as a survivor nothing could kill.
    let found = mutators("fn f() { if (true) { g(); } }", "cond");

    assert!(!found.contains(&"cond.always_true"), "{found:?}");
    assert!(found.contains(&"cond.always_false"), "{found:?}");
}

#[test]
fn a_parenthesised_arithmetic_expression_is_still_perturbable() {
    // A caller sometimes parenthesises an argument for its own clarity, and that should not
    // hide the arithmetic inside it from the family whose whole purpose is asking whether an
    // off-by-one there would be caught.
    let found = mutators("fn f(a: i32, b: i32) { g((a + b)); }", "expr");

    assert!(found.contains(&"expr.increment"), "{found:?}");
}

/// A constant whose declaration says it is not a number is not perturbed.
///
/// Constants are among the most worthwhile things this family has to offer, but their spelling
/// says nothing about the type, and this codebase alone is full of `const PREFIX: &str`. Adding one
/// to those is `E0369` every time: a mutant that cannot compile, and a share of a rollback round
/// spent finding that out.
#[test]
fn a_constant_the_file_declares_as_text_is_not_perturbed() {
    let found = mutators(r#"const PREFIX: &str = "x"; fn f() { g(PREFIX); }"#, "expr");

    assert!(!found.contains(&"expr.increment"), "{found:?}");
}

/// The declaration is read in both directions, so a quiet name that is a number still perturbs.
#[test]
fn a_constant_the_file_declares_as_a_number_is_still_perturbed() {
    let found = mutators("const LIMIT: usize = 4; fn f() { g(LIMIT); }", "expr");

    assert!(found.contains(&"expr.increment"), "{found:?}");
}

#[test]
fn a_numeric_type_qualifier_proves_an_external_constant_is_numeric() {
    for source in [
        "fn f() { g(usize::MAX); }",
        "use std::usize::MAX; fn f() { g(MAX); }",
        "use std::usize::MAX as LIMIT; fn f() { g(LIMIT); }",
    ] {
        let found = candidates(source, "@default");

        assert!(
            found
                .iter()
                .any(|candidate| candidate.mutator == "expr.increment" && candidate.confidence == Confidence::Proven),
            "{source}: {found:?}"
        );
        assert!(
            found
                .iter()
                .any(|candidate| candidate.mutator == "expr.decrement" && candidate.confidence == Confidence::Proven),
            "{source}: {found:?}"
        );
    }
}

#[test]
fn dependency_modules_named_like_primitives_do_not_prove_constants() {
    let source = "fn f() { consume(dependency::usize::MAX); }";

    let defaults = candidates(source, "@default");
    assert!(
        defaults
            .iter()
            .all(|candidate| candidate.mutator != "expr.increment" && candidate.mutator != "expr.decrement"),
        "{defaults:?}"
    );
    let explicit = candidates(source, "expr.increment,expr.decrement");
    assert_eq!(explicit.len(), 2, "{explicit:?}");
    assert!(explicit.iter().all(|candidate| candidate.confidence == Confidence::Optimistic));
}

#[test]
fn qualified_aliases_do_not_borrow_root_type_default_evidence() {
    let source = "
        struct Value;
        mod definitions { pub mod aliases { pub type Value = bool; } }
        use crate::definitions::aliases;
        fn f() -> aliases::Value { original() }
    ";
    let found = candidates(source, "fn_value.default");

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn cross_file_qualified_aliases_do_not_borrow_root_type_default_evidence() {
    let defaults_file = syn::parse_file("struct Value;").expect("the defaults fixture parses");
    let defaults = Defaults::of_in(&defaults_file, &CfgSet::unconditional());
    for source in [
        "mod model { pub type Value = bool; } fn f() -> model::Value { original() }",
        "mod model { pub type Value = bool; } use model::Value; fn f() -> Value { original() }",
    ] {
        let file = SourceFile::parse("model.rs", source.to_owned()).expect("the candidate fixture parses");
        let found = collect_with(
            &file,
            &Selection::parse("fn_value.default").expect("the selector resolves"),
            &CfgSet::unconditional(),
            &defaults,
        );

        assert!(found.is_empty(), "{source}: {found:?}");
    }
}

#[test]
fn local_aliases_keep_their_file_module_and_inline_module_identity() {
    for (inline, defaulted) in [(false, false), (false, true), (true, false), (true, true)] {
        let derive = if defaulted { "" } else { "#[derive(Default)]" };
        let root = SourceFile::parse("lib.rs", format!("{derive} struct Value; mod model;")).unwrap();
        let derive = if defaulted { "#[derive(Default)]" } else { "" };
        let declarations = format!("{derive} pub struct Value; type Alias = Value; fn f() -> Alias {{ original() }}");
        let source = if inline {
            format!("mod nested {{ {declarations} }}")
        } else {
            declarations
        };
        let file = SourceFile::parse("model.rs", source).unwrap();
        let cfg = CfgSet::unconditional();
        let mut defaults = Defaults::of_source_in(&root.ast, &cfg, "lib.rs");
        defaults.absorb(Defaults::of_source_in(&file.ast, &cfg, "model.rs"));
        defaults.bind_sources(&[
            ("lib.rs".into(), "lib.rs".into(), Vec::new()),
            ("model.rs".into(), "lib.rs".into(), vec!["model".into()]),
        ]);
        let found = collect_with(&file, &Selection::parse("fn_value.default").unwrap(), &cfg, &defaults);
        assert_eq!(
            found.len(),
            usize::from(defaulted),
            "inline={inline}, defaulted={defaulted}: {found:?}"
        );
        if defaulted {
            assert_eq!(found[0].confidence, Confidence::Proven);
            assert_eq!(found[0].replacement, "Default::default()");
        }
    }
}

#[test]
fn conditional_let_temporary_borrows_keep_the_binding_and_body_in_one_guard() {
    for construct in [
        "if let Some(value) = Some(make().as_str()) { consume(value); }",
        "while let Some(value) = Some(make().as_str()) { consume(value); break; }",
        "if true && let Some(value) = Some(make().as_str()) { consume(value); }",
        "while true && let Some(value) = Some(make().as_str()) { consume(value); break; }",
    ] {
        let source = format!("fn f() {{ {construct} }}");
        let found = candidates(&source, "option.some_to_none");
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        assert_eq!(&source[found[0].span.clone()], construct);
        assert_eq!(found[0].shape, Shape::Expr);
        assert_eq!(found[0].replacement, construct.replace("Some(make().as_str())", "None"));
    }
}

#[test]
fn screaming_case_and_nonnumeric_qualifiers_do_not_guess_numeric() {
    for source in [
        "fn f() { g(JUSTFILE_PATH); }",
        "fn f() { g(FmtSpan::NONE); }",
        "fn f() { g(DateTime::UNIX_EPOCH); }",
        "use tracing_subscriber::fmt::format::FmtSpan as SPAN; fn f() { g(SPAN); }",
    ] {
        let found = candidates(source, "expr");

        assert!(found.is_empty(), "{source}: {found:?}");
    }
}

/// An associated constant is declared just as plainly as a free one.
#[test]
fn an_associated_constant_declared_as_text_is_not_perturbed() {
    let found = mutators(
        r#"struct S; impl S { const NAME: &'static str = "s"; } fn f() { g(S::NAME); }"#,
        "expr",
    );

    assert!(!found.contains(&"expr.increment"), "{found:?}");
}

/// Two declarations disagreeing about a name leave it unknown rather than letting one win.
///
/// Without type resolution there is no way to say which `CAP` a bare `CAP` reached, and being wrong
/// here costs a build. Neither answer is taken, which for this family means no perturbation.
#[test]
fn a_constant_two_declarations_disagree_about_is_not_perturbed() {
    let source = r#"struct A; struct B; impl A { const CAP: usize = 1; } impl B { const CAP: &'static str = "b"; } fn f() { g(CAP); }"#;
    let found = mutators(source, "expr");

    assert!(!found.contains(&"expr.increment"), "{found:?}");
}

/// Text the source builds on the spot is never perturbed, whatever else looked numeric.
///
/// `format!` has one result type, and the sum of a `String` and a `&str` is a `String` however
/// numeric either side looked. Both are decidable from the syntax alone, which is what makes
/// them worth refusing rather than paying a build to discover.
#[test]
fn text_the_source_builds_on_the_spot_is_not_perturbed() {
    for source in [
        r#"fn f(n: usize) { g(format!("{n}")); }"#,
        "fn f(n: usize) { g(n.to_string()); }",
        r#"fn f() { g("a".to_owned()); }"#,
        r#"const NAME: &str = "n"; fn f(s: String) { g(s + NAME); }"#,
    ] {
        let found = mutators(source, "expr");

        assert!(!found.contains(&"expr.increment"), "{source}: {found:?}");
        assert!(!found.contains(&"expr.decrement"), "{source}: {found:?}");
    }
}

#[test]
fn a_parenthesised_callee_is_still_recognised_by_its_type() {
    // `(Vec::new)()` calls a parenthesised path, which is unusual but legal Rust, and the
    // qualifying type still has to be read through the parentheses. Missing it here would
    // offer `+ 1` on a `Vec`, a mutant that can never compile.
    let found = mutators("fn f() { g((Vec::new)()); }", "expr");

    assert!(!found.contains(&"expr.increment"), "{found:?}");
}

#[test]
fn an_assignment_already_holding_a_default_is_left_alone() {
    // Replacing `Default::default()` with `Default::default()` reproduces the original
    // program exactly, so the mutant could never be caught and would sit in every report as a
    // permanent, uninformative survivor.
    let found = mutators("fn f(mut n: i32) { n = Default::default(); }", "assign_value");

    assert!(!found.contains(&"assign_value.default"), "{found:?}");
}

#[test]
fn a_parenthesised_default_call_is_still_recognised() {
    let found = mutators("fn f(mut n: i32) { n = (Default::default()); }", "assign_value");

    assert!(!found.contains(&"assign_value.default"), "{found:?}");
}

#[test]
fn a_trait_default_bound_suppresses_an_identical_assignment_mutant() {
    let source = "trait Builder<T: Default> { fn build(mut value: T) { value = T::default(); } }";
    let found = mutators(source, "assign_value");

    assert!(!found.contains(&"assign_value.default"), "{found:?}");
}

#[test]
fn a_bare_call_to_a_capacity_named_function_is_not_perturbed() {
    // `with_capacity(5)` names an allocation strategy rather than a behavior even when it is
    // not qualified by the type it belongs to, and perturbing its result would ask a question
    // about a performance decision rather than about the program.
    let found = mutators("fn f() { h(with_capacity(5)); }", "expr");

    assert!(!found.contains(&"expr.increment"), "{found:?}");
}

#[test]
fn a_parenthesised_type_the_caller_chooses_is_still_treated_as_abstract() {
    // `D::Error` wrapped in redundant parentheses is exactly as unconstrained as the bare
    // form, and a rule that stopped recognising it once parenthesised would start inventing
    // `Default::default()` values for a type nothing promises has one.
    let source = "fn f<D: Reader>(d: D) -> Result<usize, (D::Error)> { g(d); Ok(1) }";
    let found = candidates(source, "fn_value");

    assert!(
        !found.iter().any(|c| c.replacement.contains("Err(Default::default())")),
        "{found:?}"
    );
}

#[test]
fn a_parenthesised_numeric_type_annotation_still_marks_a_binding_numeric() {
    // `let x: (i32) = 1;` writes down a numeric type just as plainly as `let x: i32 = 1;`
    // does, and a reader would not expect the redundant parentheses to hide that fact from the
    // family that decides whether a bare identifier is worth perturbing.
    let found = mutators("fn f() { let x: (i32) = 1; g(x); }", "expr");

    assert!(found.contains(&"expr.increment"), "{found:?}");
}

#[test]
fn a_parenthesised_callee_path_still_names_the_variant_it_constructs() {
    // `(Some)(1)` calls a parenthesised path, which is legal Rust and behaves exactly like
    // `Some(1)`; missing the wrapped path here would quietly drop `option.some_to_none` for
    // every call written this way.
    let found = mutators("fn f() { let _ = (Some)(1); }", "option");

    assert!(found.contains(&"option.some_to_none"), "{found:?}");
}

#[test]
fn a_lifetime_generic_parameter_never_needs_a_default_bound() {
    // Only a type parameter can carry a `Default` bound in the first place, so a lifetime
    // sitting beside one in the same parameter list has to be skipped rather than treated as
    // an undefaulted type parameter, or it would be reported as a type this tool cannot
    // assume a `Default` for.
    let source = "fn f<'a, D: Reader>(d: &'a D) -> Result<usize, D::Error> { g(d); Ok(1) }";
    let found = candidates(source, "fn_value");

    assert!(
        !found.iter().any(|c| c.replacement.contains("Err(Default::default())")),
        "{found:?}"
    );
}

/// Without type resolution the classification is by name, so a locally defined type spelled
/// `Vec` cannot be told apart by its name alone. It is told apart by its shape: the standard
/// `Vec` carries an element type and this one carries nothing, so it is not read as the
/// standard one and the family falls back to the guess that fits any type.
#[test]
fn a_local_type_that_shares_a_collection_name_but_has_no_generics_falls_back_to_default() {
    let source = "struct Vec; fn f() -> Vec { Vec }";
    let found = candidates(source, "fn_value");

    assert!(found.iter().all(|c| c.replacement == "Default::default()"), "{found:?}");
}

#[test]
fn a_bare_box_with_no_default_evidence_is_not_invented() {
    // `Box` is only as unconstructable as whatever it wraps, and asking what it wraps when
    // nothing was written down should be answered with "nothing", not with a guess. A `Box`
    // spelled without its argument at all — a locally shadowed name, since the real type
    // always requires one — must not be mistaken for `Box<dyn Trait>`, which is why it holds
    // the `err_default` mutant rather than losing it.
    let source = "struct Box; fn f() -> Result<i32, Box> { g() }";
    let found = candidates(source, "fn_value");

    assert!(!found.iter().any(|c| c.replacement == "Err(Default::default())"), "{found:?}");
}

#[test]
fn a_return_type_nested_deeper_than_the_recursion_bound_falls_back_to_default() {
    let source = "fn f() -> Option<Option<Option<Option<bool>>>> { None }";
    let found = candidates(source, "fn_value");

    assert!(found.iter().any(|c| c.replacement.contains("Default::default()")), "{found:?}");
}

#[test]
fn deeply_nested_shadowed_strings_do_not_gain_a_default_at_the_depth_limit() {
    let source = "struct String; fn f() -> Option<Option<Option<String>>> { original() }";
    let found = candidates(source, "fn_value");
    assert_eq!(
        found.iter().map(|candidate| candidate.replacement.as_str()).collect::<Vec<_>>(),
        ["None", "Some(None)", "Some(Some(None))"]
    );
}

#[test]
fn an_option_whose_payload_is_a_type_the_caller_chooses_offers_only_none() {
    // Just as with `Result`, an `Option<D::Error>` cannot be given a `Some(..)` mutant without
    // guessing at a `Default` nothing promises exists, so the abstract payload has to leave
    // the family with nothing to offer beyond the value it can always name: absence itself.
    let source = "fn f<D: Reader>(d: D) -> Option<D::Error> { g(d) }";
    let found = candidates(source, "fn_value");

    assert!(found.iter().any(|c| c.replacement == "None"), "{found:?}");
    assert!(!found.iter().any(|c| c.replacement.contains("Some")), "{found:?}");
}

#[test]
fn a_result_whose_success_payload_is_abstract_offers_no_ok_mutant() {
    // The mirror image of the caller-chosen-error case: when it is the success side that
    // cannot be given a `Default`, the family still owes the reader the error mutant it can
    // name, but must not fabricate a value for the side it cannot.
    let source = "fn f<D: Reader>(d: D) -> Result<D::Error, u8> { g(d) }";
    let found = candidates(source, "fn_value");

    assert!(!found.iter().any(|c| c.replacement.starts_with("Ok(")), "{found:?}");
    assert!(found.iter().any(|c| c.replacement == "Err(Default::default())"), "{found:?}");
}

#[test]
fn a_wide_tuple_return_is_capped_rather_than_multiplied_out_in_full() {
    // Every element of a tuple return multiplies the count of mutants by its own number of
    // values, so a tuple of several booleans would otherwise cost dozens of mutants for one
    // function. The cap exists precisely to stop that multiplication, and this is the fixture
    // that forces the running total past it mid-build.
    let source = "fn f() -> (bool, bool, bool, bool, bool) { (true, true, true, true, true) }";
    let found = candidates(source, "fn_value.tuple");

    assert!(found.len() <= 8, "{found:?}");
    assert!(!found.is_empty(), "{found:?}");
}

#[test]
fn a_destructured_parameter_contributes_no_binding_to_perturb() {
    // A tuple-pattern parameter never binds a plain identifier the way `a: i32` does, so there
    // is no name this family could look up later when deciding whether some later expression
    // is the numeric parameter it appears to be. Recording nothing for it, rather than
    // guessing at one of its parts, is what keeps that later lookup honest.
    let source = "fn f((a, b): (i32, i32)) -> i32 { let a = a; a + b }";
    let found = mutators(source, "expr");

    assert!(found.contains(&"expr.increment"), "{found:?}");
}

#[test]
fn a_parenthesised_return_type_is_still_classified_by_the_type_it_wraps() {
    // Redundant parentheses around a return type are legal and occasionally left behind by a
    // refactor; a reader would expect `(Vec<i32>)` to offer exactly what `Vec<i32>` offers; if
    // the parentheses hid the type from classification, the whole `fn_value` family would fall
    // silent for a function that has plenty to offer.
    let found = mutators("fn f() -> (Vec<i32>) { make() }", "fn_value");

    assert!(found.contains(&"fn_value.empty_collection"), "{found:?}");
}

#[test]
fn a_lifetime_argument_ahead_of_a_result_payload_is_skipped_rather_than_counted() {
    // `Result`'s two payload types are found by position among a path's generic arguments, but
    // a written-out lifetime shares that argument list. Counting it as though it were a type
    // would shift every position after it by one and hand the wrong payload to the wrong side
    // of the `Result`.
    let found = candidates("fn f() -> Result<'static, u8> { Ok(1) }", "fn_value.ok");

    assert!(found.iter().any(|c| c.replacement == "Ok(0)"), "{found:?}");
}

/// A body that already spells one of the values the family offers would be replaced by itself.
/// The compiled program is identical, so no test can tell the mutant from the original and it
/// survives every suite that will ever exist — a permanent accusation against tests that had
/// nothing to answer. The sibling values are still worth offering, so only the duplicate goes.
#[test]
fn a_replacement_identical_to_the_body_it_replaces_is_not_offered() {
    let found = candidates("fn f() -> bool { true }", "fn_value");

    assert!(
        found.iter().all(|c| c.replacement != "true"),
        "a body of `true` must not be replaced by `true`: {found:?}"
    );
    assert!(
        found.iter().any(|c| c.replacement == "false"),
        "the other value must survive: {found:?}"
    );
}

/// Layout must not decide the answer, since the question is whether the compiled program
/// changes. A body spread over several lines is the same program as one on a single line, and
/// comparing the text rather than the tokens would call the second a no-op and the first a
/// mutant.
#[test]
fn the_no_op_test_reads_tokens_rather_than_layout() {
    let found = candidates("fn f() -> Option<u8> {\n    // a note\n    None\n}", "fn_value.none");

    assert!(found.is_empty(), "{found:?}");
}

/// A body doing more than producing the value is not reproduced by that value alone, however
/// the two end. Dropping the statement is exactly what the mutant is asking about, so this one
/// must be kept.
#[test]
fn a_body_ending_in_the_offered_value_is_still_mutated() {
    let found = candidates("fn f(c: &Cell<u8>) -> bool { c.set(1); true }", "fn_value.bool_true");

    assert!(found.iter().any(|c| c.replacement == "true"), "{found:?}");
}

/// `Default::default()` inside `impl Default` names the function it is replacing, so the
/// mutant is unbounded recursion. It cannot be killed by a test seeing a wrong value, only by
/// the stack running out, which costs a full timeout to reach and is the slowest verdict there
/// is. Mutants elsewhere in the same body are ordinary and must be kept — which is why the
/// whole `impl` is not simply skipped.
#[test]
fn the_default_method_of_a_default_impl_is_not_replaced_by_a_call_to_itself() {
    let source = "impl Default for Thing { fn default() -> Self { Thing { n: 7 } } }";
    let found = candidates(source, "all");

    assert!(
        found.iter().all(|c| c.replacement != "Default::default()"),
        "`default` must not be replaced by a call to itself: {found:?}"
    );
    assert!(
        found.iter().any(|c| c.mutator == "literal.int_increment"),
        "other mutants in the same body must be kept: {found:?}"
    );
}

/// The rule is about the trait, not the name. An inherent `default` does not shadow
/// `Default::default`, so replacing its body with one is an ordinary mutant, and a differently
/// named method inside `impl Default` is not what `Default::default()` resolves to either.
#[test]
fn only_the_default_method_of_a_default_impl_loses_that_replacement() {
    let inherent = candidates(
        "#[derive(Default)] struct Thing { n: u8 } impl Thing { fn default() -> Self { Thing { n: 7 } } }",
        "fn_value.default",
    );

    assert!(!inherent.is_empty(), "an inherent `default` is not the trait method: {inherent:?}");

    let sibling = candidates(
        "#[derive(Default)] struct Other { n: u8 } struct Thing; impl Default for Thing { fn default() -> Self { Thing } } impl Thing { fn helper() -> Other { Other { n: 7 } } }",
        "fn_value.default",
    );

    assert!(!sibling.is_empty(), "a sibling method is not the trait method: {sibling:?}");
}

#[test]
fn a_concrete_self_without_default_is_not_replaced_with_default() {
    let source = "struct Thing; impl Thing { fn make() -> Self { Self } }";
    let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
    let selection = Selection::parse("fn_value.default").unwrap();
    let defaults = Defaults::of(&file.ast);
    let found = collect_with(&file, &selection, &CfgSet::unconditional(), &defaults);

    assert!(found.is_empty(), "`Thing` does not implement `Default`: {found:?}");
}

#[test]
fn a_concrete_self_associated_type_without_default_is_not_defaulted() {
    let source = "
        struct Error;
        struct Thing;
        trait Make { type Err; fn make() -> Result<Self, Self::Err>; }
        impl Make for Thing {
            type Err = Error;
            fn make() -> Result<Self, Self::Err> { unreachable!() }
        }
    ";
    let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
    let selection = Selection::parse("fn_value.err_default").unwrap();
    let defaults = Defaults::of(&file.ast);
    let found = collect_with(&file, &selection, &CfgSet::unconditional(), &defaults);

    assert!(found.is_empty(), "`Self::Err` resolves to non-defaultable `Error`: {found:?}");
}

#[test]
fn the_standard_fmt_result_alias_gets_a_compiling_result_value() {
    let found = candidates(
        "use std::fmt::{self, Display}; impl Display for Thing { fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(\"x\") } }",
        "fn_value",
    );

    assert!(
        found.iter().any(|candidate| candidate.replacement == "Ok(Default::default())"),
        "`fmt::Result` should be recognized as `Result<(), fmt::Error>`: {found:?}"
    );
    assert!(
        found.iter().all(|candidate| candidate.replacement != "Default::default()"),
        "`Result` itself does not implement `Default`: {found:?}"
    );
}

#[test]
fn a_renamed_standard_fmt_result_gets_a_compiling_result_value() {
    let found = candidates("use std::fmt::Result as FmtResult; fn fmt() -> FmtResult { Ok(()) }", "fn_value");

    assert!(
        found
            .iter()
            .any(|candidate| candidate.mutator == "fn_value.ok_default" && candidate.replacement == "Ok(Default::default())"),
        "`std::fmt::Result` keeps its identity through an import rename: {found:?}"
    );
    assert!(
        found.iter().all(|candidate| candidate.replacement != "Default::default()"),
        "`Result` itself does not implement `Default`: {found:?}"
    );
}

#[test]
fn an_absolute_standard_type_ignores_a_shadowing_root_module() {
    let source = "mod std { pub mod fmt { pub type Result = String; } } fn fmt() -> ::std::fmt::Result { Ok(()) }";
    let found = candidates(source, "@default");

    assert!(
        found
            .iter()
            .any(|candidate| candidate.mutator == "fn_value.ok_default" && candidate.confidence == Confidence::Proven),
        "{found:?}"
    );
}

#[test]
fn an_absolute_standard_import_ignores_a_shadowing_root_module() {
    let source =
        "mod std { pub mod fmt { pub type Result = String; } } use ::std::fmt::Result as FmtResult; fn fmt() -> FmtResult { Ok(()) }";
    let found = candidates(source, "@default");

    assert!(
        found
            .iter()
            .any(|candidate| candidate.mutator == "fn_value.ok_default" && candidate.confidence == Confidence::Proven),
        "{found:?}"
    );
}

#[test]
fn standard_time_types_are_not_replaced_with_default() {
    for source in [
        "use std::time::Instant; fn now() -> Instant { Instant::now() }",
        "fn epoch() -> std::time::SystemTime { std::time::UNIX_EPOCH }",
    ] {
        let found = candidates(source, "fn_value.default");

        assert!(found.is_empty(), "the standard time type has no `Default`: {found:?}");
    }
}

/// A reference cannot point at a temporary, so `&Default::default()` would not compile and the
/// family would otherwise pass over every reference-returning function in silence. Leaking a box gives
/// a `&'static mut T`, which lives long enough for any signature, and the values are the
/// element type's own.
///
/// A shared reference is reborrowed rather than left to coerce. Coercion is enough in a return
/// position, but not where the value is what a type is *inferred* from — an
/// `impl Iterator<Item = &T>` would infer `Once<&mut T>` and be withdrawn as unviable.
#[test]
fn a_shared_reference_return_is_not_fabricated_by_leaking_a_box() {
    let found = candidates("fn f(v: &Vec<String>) -> &String { &v[0] }", "fn_value");

    assert!(found.is_empty(), "{found:?}");
}

/// A mutable reference is not reborrowed, because `Box::leak` already yields exactly that.
#[test]
fn a_mutable_reference_return_is_not_fabricated_by_leaking_a_box() {
    let found = candidates("fn f(v: &mut Vec<u8>) -> &mut u8 { &mut v[0] }", "fn_value");

    assert!(found.is_empty(), "{found:?}");
}

/// A reference to something abstract still yields nothing. `Box::new` needs a value of the
/// pointee type, and a trait object names a capability rather than a type, so there is none to
/// make — the leak does not rescue this case and must not be offered for it.
#[test]
fn a_reference_to_a_trait_object_is_still_left_alone() {
    let found = candidates("fn f(&self) -> &dyn Debug { &self.inner }", "fn_value");

    assert!(found.is_empty(), "{found:?}");
}

/// Only the last segment of a path is compared against the standard names, so a local type is
/// told apart by the type arguments it carries. `mine::Vec` takes none where the standard `Vec`
/// takes one, and calling `mine::Vec::new()` would not compile; the generic guess is offered
/// instead, which at least stands a chance.
#[test]
fn a_local_type_wearing_a_standard_name_is_not_treated_as_the_standard_one() {
    let source = "mod mine { pub struct Vec { pub n: i32 } } fn f() -> mine::Vec { mine::Vec { n: 4 } }";
    let found = candidates(source, "fn_value");

    assert!(found.iter().all(|c| c.replacement == "Default::default()"), "{found:?}");
}

/// The same rule applies to `Cow`, where the trap is sharper: a replacement that hard-codes
/// `std::borrow::Cow` names a different type from the one being returned.
#[test]
fn a_local_cow_is_not_given_the_standard_cow_constructor() {
    let source = "mod mine { pub struct Cow { pub n: i32 } } fn f() -> mine::Cow { mine::Cow { n: 5 } }";
    let found = candidates(source, "fn_value");

    assert!(found.iter().all(|c| !c.replacement.contains("std::borrow")), "{found:?}");
}

/// Qualification must keep working, since that is why only the last segment is compared. A
/// fully written `std::vec::Vec` is the standard one and keeps every value it had.
#[test]
fn a_fully_qualified_standard_type_is_still_recognised() {
    let source = "fn f() -> std::vec::Vec<i32> { std::vec::Vec::from([1]) }";
    let found = candidates(source, "fn_value");

    assert!(found.iter().any(|c| c.replacement == "std::vec::Vec::new()"), "{found:?}");
}

/// `type Result<T> = core::result::Result<T, MyError>` is everywhere in real crates. The error
/// is whatever the alias fixed it to, which is almost never something with a `Default`, so
/// guessing at it produced a mutant that did not compile. The `Ok` values are unaffected,
/// because those come from the argument the alias does spell.
#[test]
fn an_aliased_result_is_not_given_an_error_it_cannot_name() {
    let found = candidates("fn f() -> Result<i32> { g() }", "fn_value");

    assert!(found.iter().all(|c| c.mutator != "fn_value.err_default"), "{found:?}");
    assert!(found.iter().any(|c| c.replacement == "Ok(0)"), "{found:?}");
}

/// The error value is still offered when the path names the error, which is the case the rule
/// above must not disturb.
#[test]
fn a_result_that_names_its_error_still_offers_one() {
    let found = candidates("fn f() -> Result<i32, String> { g() }", "fn_value");

    assert!(found.iter().any(|c| c.mutator == "fn_value.err_default"), "{found:?}");
}

/// A lifetime is not a type argument, so `Cow<'a, str>` names one type and must still be
/// recognised despite carrying two arguments in the source.
#[test]
fn a_lifetime_does_not_count_towards_the_type_arguments() {
    let found = candidates("fn f() -> Cow<'static, str> { borrow() }", "fn_value");

    assert!(found.is_empty(), "{found:?}");
}

fn span_of(text: &str, needle: &str) -> core::ops::Range<usize> {
    let start = text.find(needle).expect("the needle must be in the text");

    start..start + needle.len()
}

/// A selection that reads none of the pre-pass indexes must collect exactly what a full one does.
///
/// The whole-file pre-pass is skipped when no selected mutator consults it, and skipping work is
/// only safe if it is invisible: the candidates a narrow selection yields have to be the ones a
/// selection that *does* build the indexes yields for those same mutators. When the gate was
/// first written it missed `result.ok_to_err`, which reads the import index to decide whether an
/// `Err` is constructible, and five mutants changed — a gate on an index is wrong exactly when
/// its output stops matching the ungated walk.
#[test]
fn a_selection_that_needs_no_pre_pass_collects_what_a_full_one_does() {
    let source = "\
use std::io::Error;
const CAP: usize = 8;
struct Held { count: usize }
fn f(held: &Held) -> Result<usize, Error> {
for i in 0..CAP {
    if held.count < i && i > 1 {
        return Ok(i);
    }
}
Ok(0)
}
";

    let shape = |found: Vec<Candidate>| -> Vec<String> {
        found
            .into_iter()
            .filter(|c| c.mutator.starts_with("relational."))
            .map(|c| format!("{c:?}"))
            .collect()
    };

    let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
    let narrow = shape(collect(&file, &Selection::parse("relational").unwrap()));
    let full = shape(collect(&file, &Selection::everything()));

    assert!(
        !narrow.is_empty(),
        "the fixture must offer relational sites for this to prove anything"
    );
    assert_eq!(narrow, full);
}
/// A file that is not plain ASCII survives collection with its spans, text and columns intact.
///
/// Every other fixture in this workspace is an ASCII string literal with Unix line endings,
/// and every stage downstream of the parser is byte-offset arithmetic. A byte-offset slip on a
/// multi-byte identifier does not fail loudly — it records the wrong `original`, reports the
/// wrong column, and splices the guard through the middle of a character, which is a build
/// failure blamed on the tree rather than on the tool. Real repositories contain all three of
/// these: a byte-order mark, `\r\n` terminators and non-ASCII identifiers and literals.
///
/// The oracle is deliberately not `file.slice`, which is the same arithmetic the recording
/// used. It is `find` over the text, which knows nothing about spans.
#[test]
fn a_file_with_a_byte_order_mark_crlf_endings_and_multibyte_text_keeps_its_spans() {
    let source = "\u{feff}fn tälle(gröÿe: usize) -> bool {\r\n    let ändern = \"ünïcøde\";\r\n\r\n    gröÿe < ändern.len()\r\n}\r\n";
    let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
    let found = into_definitions(&file, collect(&file, &Selection::parse("relational").unwrap()));

    assert!(!found.is_empty(), "nothing was collected from a non-ASCII file");

    assert!(
        !file.text.starts_with('\u{feff}'),
        "the mark has to be gone, or every span below is three bytes out"
    );

    for mutant in &found {
        assert_eq!(
            file.text.get(mutant.site.span.clone()),
            Some(mutant.site.original.as_str()),
            "the recorded original is not the text at the span"
        );

        let line = file.text.lines().nth(mutant.site.line - 1).expect("the line exists");

        assert_eq!(
            line.chars().nth(mutant.site.column - 1),
            mutant.site.original.chars().next(),
            "the column does not point at the start of `{}` on line {}",
            mutant.site.original,
            mutant.site.line
        );
    }

    // The site itself, found without going anywhere near a span.
    let comparison = found
        .iter()
        .find(|mutant| mutant.site.original == "gröÿe < ändern.len()")
        .expect("the comparison over multi-byte operands was collected");

    assert_eq!(comparison.site.line, 4, "the CRLF terminators shifted the line number");
    assert_eq!(comparison.site.column, 5, "the multi-byte indent shifted the column");
}

/// The same file instruments into something that still parses and still says what it said.
///
/// Collection recording the right bytes is half of it; the splice has to put them back. A cut
/// on a byte that is not a character boundary produces invalid UTF-8 in the middle of a source
/// file, and a splice that is merely off by a byte silently changes an identifier.
#[test]
fn a_non_ascii_file_instruments_into_source_that_still_parses() {
    let source = "\u{feff}fn tälle(gröÿe: usize) -> bool {\r\n    let ändern = \"ünïcøde\";\r\n\r\n    gröÿe < ändern.len()\r\n}\r\n";
    let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
    let found = into_definitions(&file, collect(&file, &Selection::parse("relational").unwrap()));
    let mutations: Vec<_> = found
        .iter()
        .enumerate()
        .map(|(ordinal, mutant)| AssignedMutant::new(Ordinal::new(u32::try_from(ordinal).unwrap()), mutant))
        .collect();
    let instrumented = instrument(&file.text, &mutations).expect("instruments");

    let _ = parse_file(&instrumented).expect("the instrumented file no longer parses");

    for identifier in ["tälle", "gröÿe", "ändern", "ünïcøde"] {
        assert!(
            instrumented.contains(identifier),
            "`{identifier}` did not survive instrumentation:\n{instrumented}"
        );
    }
}

// ---- Values the site states for itself. --------------------------------------------------

/// Every replacement collected under the `fn_value` family, in emission order.
fn fn_values(source: &str) -> Vec<(&'static str, String)> {
    candidates(source, "fn_value")
        .into_iter()
        .map(|c| (c.mutator, c.replacement.to_string()))
        .collect()
}

/// A stated value replaces what the return type made the tool guess.
///
/// The point of the attribute: the author knows a value that is wrong in a way their suite should
/// notice, and `false`, `0` or `String::new()` was not it. Emitting the guess as well would ask
/// the same question twice at one site and charge the suite for failing to answer the version its
/// author had already rejected.
///
/// The last two are the guess that most often turns out not to compile: behind an alias or an
/// associated type there is a concrete type the collector cannot see, and `Default::default()` is
/// a hope that it implements `Default`. A stated value is how that hope becomes knowledge.
#[test]
fn a_stated_value_displaces_the_guessed_ones() {
    for (source, stated, guessed) in [
        ("fn f() -> bool { g() }", "#[gamma::value(h())] fn f() -> bool { g() }", "false"),
        ("fn f() -> i32 { g() }", "#[gamma::value(h())] fn f() -> i32 { g() }", "0"),
        (
            "fn f() -> String { g() }",
            "#[gamma::value(h())] fn f() -> String { g() }",
            "String::new()",
        ),
    ] {
        assert!(
            fn_values(source).iter().any(|(_, value)| value == guessed),
            "the premise is that `{guessed}` is guessed"
        );
        let found = candidates(stated, "fn_value");
        assert_eq!(fn_values(stated), vec![("fn_value.stated", "h()".to_owned())], "for `{source}`");
        assert!(
            found.iter().all(|candidate| candidate.confidence == Confidence::Explicit),
            "stated values are explicit for `{source}`: {found:?}"
        );
    }
}

/// The shapes whose types the tool refuses to guess a value for, each with a value stated.
///
/// A type parameter, an associated type reached through one, a trait object and an opaque return
/// are all types the collector cannot see a constructor behind — it parses, it does not resolve —
/// so each one silently costs a site its `fn_value` mutant. The attribute is the way back: the
/// author can see the constructor, and says it.
const WITHHELD: &[(&str, &str)] = &[
    ("fn f<T: Bound>(t: T) -> T { g(t) }", "t"),
    ("fn f<I: Iterator>(i: I) -> I::Item { g(i) }", "i.next().unwrap()"),
    ("fn f() -> Box<dyn Reader> { g() }", "Box::new(Empty)"),
    ("fn f() -> impl Reader { g() }", "Empty"),
];

/// A site the tool declines to guess for gets a mutant once the value is stated.
///
/// Half of F4's reason to exist: these sites are not hard to mutate, they are hard to *guess* a
/// mutant for, and the difference showed up as a hole in the population rather than as a question.
#[test]
fn a_stated_value_adds_a_mutant_where_none_was_guessed() {
    for (source, expression) in WITHHELD {
        assert!(
            fn_values(source).is_empty(),
            "the premise is that `{source}` yields no guessed value"
        );

        let stated = format!("#[gamma::value({expression})]\n{source}");

        assert_eq!(
            fn_values(&stated),
            vec![("fn_value.stated", (*expression).to_owned())],
            "for `{source}`"
        );
    }
}

/// An `impl Iterator` return keeps the splice its type needs when the value is stated.
///
/// Both arms of the guard have to be wrapped so they share one type, and that is decided by the
/// signature rather than by where the value came from. Emitting a stated value as a plain block
/// would produce a mutant that cannot compile for a reason the author had no way to see.
#[test]
fn a_stated_value_on_an_iterator_return_keeps_the_iterator_shape() {
    let found = candidates(
        "#[gamma::value(core::iter::empty())]\nfn f() -> impl Iterator<Item = u8> { g() }",
        "fn_value",
    );

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].shape, Shape::IterBlock);
}

/// The expression reaches the mutant exactly as written.
///
/// It is shown in reports and spliced into the file, so a re-rendering that turns `Config { n: 1 }`
/// into `Config { n : 1 }` puts text in the author's diff that the author did not write.
#[test]
fn the_stated_expression_reaches_the_mutant_verbatim() {
    let found = fn_values("#[gamma::value(Some(Config { n: 1 }))]\nfn f() -> Option<Config> { g() }");

    assert_eq!(found, vec![("fn_value.stated", "Some(Config { n: 1 })".to_owned())]);
}

/// A stated value that cannot possibly type-check is still collected.
///
/// F4's rule about trust: the tool does not type-check, so it cannot tell a wrong value from a
/// right one, and guessing would mean quietly dropping the mutants of authors who were right.
/// A wrong one becomes a mutant that fails to build and is withdrawn by the same rollback that
/// withdraws every other unviable mutant, which is a reported outcome rather than a silence.
#[test]
fn a_stated_value_of_the_wrong_type_is_collected_rather_than_dropped() {
    let found = fn_values("#[gamma::value(\"not a number\")]\nfn f() -> i32 { g() }");

    assert_eq!(found, vec![("fn_value.stated", "\"not a number\"".to_owned())]);
}

/// Stating a value adds a mutant; it never takes one away.
///
/// The other half of F4's rule: the attribute is not a suppression channel. If stating a value
/// could remove mutants, an author could quietly delete the site's other questions by answering
/// one of them, and the mutation score would rise for a reason nobody reviewed.
#[test]
fn stating_a_value_leaves_every_other_family_alone() {
    let body = "fn f(a: i32, b: i32) -> i32 { if a < b { a + 1 } else { b * 2 } }";
    let plain = mutators(body, "all");
    let stated = mutators(&format!("#[gamma::value(41)]\n{body}"), "all");

    for mutator in &plain {
        if mutator.starts_with("fn_value") {
            continue;
        }

        assert_eq!(
            plain.iter().filter(|m| *m == mutator).count(),
            stated.iter().filter(|m| *m == mutator).count(),
            "`{mutator}` changed when a value was stated"
        );
    }
}

#[test]
fn default_on_registry_families_are_discoverable() {
    let file = SourceFile::parse("fixture.rs", EVERY_FAMILY_FIXTURE.to_owned()).unwrap();
    let defaults = Defaults::of(&file.ast);

    for mutator in REGISTRY.iter().filter(|mutator| mutator.default_on) {
        let mut selection = Selection::parse(mutator.name).unwrap();
        if mutator.name == "fn_value.err_with" {
            selection.set_errors(vec!["MyError::Boom".to_owned()]);
        }
        let found = collect_with(&file, &selection, &CfgSet::unconditional(), &defaults);

        assert!(
            found.iter().any(|candidate| candidate.mutator == mutator.name),
            "`{}` was not discovered: {found:#?}",
            mutator.name
        );
    }
}

#[test]
fn regex_end_anchor_is_active_after_an_even_backslash_run() {
    for source in [
        r#"struct Regex; impl Regex { fn new(_: &str) {} } fn f() { Regex::new(r"\\$"); }"#,
        r#"struct Regex; impl Regex { fn new(_: &str) {} } fn f() { Regex::new(r"\\\\$"); }"#,
    ] {
        let found = mutators(source, "regex.remove_end_anchor");

        assert_eq!(found, vec!["regex.remove_end_anchor"], "{source}: {found:?}");
    }

    let escaped = r#"struct Regex; impl Regex { fn new(_: &str) {} } fn f() { Regex::new(r"\$"); }"#;
    assert_eq!(mutators(escaped, "regex.remove_end_anchor").len(), 0);
}

/// The named error values keep the replacement indices they had before.
///
/// Their indices continue the guessed list's, so if a stated value shortened that list the
/// `--error` mutants at every annotated site would be renumbered, and a renumbered mutant is a
/// new id: suppressions by id stop matching and an incremental run re-runs work it had settled.
#[test]
fn a_stated_value_does_not_renumber_the_named_error_mutants() {
    let plain = with_errors("fn f() -> Result<i32, MyError> { Ok(1) }", &["MyError::Io"]);
    let stated = with_errors("#[gamma::value(Ok(7))]\nfn f() -> Result<i32, MyError> { Ok(1) }", &["MyError::Io"]);

    let indices = |found: &[Candidate]| -> Vec<u32> {
        found
            .iter()
            .filter(|c| c.mutator == "fn_value.err_with")
            .map(|c| c.replacement_index)
            .collect()
    };

    assert_eq!(
        indices(&plain),
        vec![3],
        "the errors follow the positively constructed guessed values"
    );
    assert_eq!(indices(&stated), indices(&plain));
    assert!(
        plain
            .iter()
            .chain(&stated)
            .filter(|candidate| candidate.mutator == "fn_value.err_with")
            .all(|candidate| candidate.confidence == Confidence::Explicit)
    );
}

/// A stated mutant does not inherit the identity of the guess it displaced.
///
/// Identity is a hash of the mutator name and the site, not of the replacement text, so reusing
/// `fn_value.default` for a stated value would give the two the same id — and a cached
/// `CompileError` against the guess would then withhold the very mutant the author wrote the
/// attribute to obtain, without a word about why.
#[test]
fn a_stated_mutant_has_an_identity_of_its_own() {
    let identify = |source: &str| -> String {
        let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
        let found = collect(&file, &Selection::parse("fn_value").unwrap());
        let mutants = into_definitions(&file, found);

        mutants
            .into_iter()
            .map(|m| m.id.to_string())
            .next()
            .expect("the fixture yields a mutant")
    };

    let guessed = identify("fn f() -> bool { g() }");
    let stated = identify("#[gamma::value(true)]\nfn f() -> bool { g() }");

    assert_ne!(guessed, stated);
}

/// A file with no attribute remains pinned to the site-counted identity baseline.
///
/// The baseline includes shared site occurrences and normalized composed replacements.
/// These ids must remain stable across runs because stored verdicts and suppressions name
/// mutants by id.
#[test]
fn a_file_that_states_nothing_uses_the_site_counted_identity_baseline() {
    let source = "fn a() -> bool { g() }\nfn b() -> Result<i32, MyError> { Ok(1) }\nfn c(x: i32) -> i32 { x + 1 }\n";
    let file = SourceFile::parse("test.rs", source.to_owned()).unwrap();
    let found = collect(&file, &Selection::parse("all").unwrap());
    let ids: Vec<String> = into_definitions(&file, found).into_iter().map(|m| m.id.to_string()).collect();

    assert_eq!(
        ids,
        vec![
            "2b643388f655",
            "6ecb982becec",
            "14fa38baad8e",
            "f1e1b2ff0afd",
            "d40ff146595d",
            "2c30ededa685",
            "6b3d0f1f4c8a",
            "7db3aae5c3f8",
            "14e9e208d250",
            "1a5c3cad1dc5",
            "806bb4676d2a",
            "e7e1046f74d6",
            "bee0a88bd144",
            "3e4f9ce3258f",
            "03ddbb807ce2",
            "680f8f10ad99",
            "1ad3b0366e51"
        ],
        "collected ids moved for a file that states no values"
    );
}

/// Methods and trait methods are annotated the same way free functions are.
///
/// The three positions are three different `syn` nodes and three different call sites in the
/// collector, so "it works on a function" says nothing about the two places most trait-shaped
/// code actually lives.
#[test]
fn a_value_can_be_stated_on_a_method_or_a_trait_method() {
    let sources = [
        "impl S { #[gamma::value(9)] fn f(&self) -> u8 { g() } }",
        "trait T { #[gamma::value(9)] fn f(&self) -> u8 { g() } }",
    ];

    for source in sources {
        assert_eq!(fn_values(source), vec![("fn_value.stated", "9".to_owned())], "for `{source}`");
    }
}

/// A stated value obeys the selection like every other mutator.
///
/// The attribute states which expression to substitute, not that the substitution must happen:
/// a run narrowed to arithmetic asked for arithmetic, and a mutator that ignored the selection
/// because a source file asked nicely would make `--mutators` mean something different per file.
#[test]
fn a_stated_value_is_still_subject_to_the_selection() {
    let source = "#[gamma::value(9)]\nfn f(a: u8) -> u8 { a + 1 }";

    assert!(
        mutators(source, "arith").iter().all(|m| *m != "fn_value.stated"),
        "{:?}",
        mutators(source, "arith")
    );
    assert!(mutators(source, "fn_value.stated").contains(&"fn_value.stated"));

    // The other half of the rule, and the one the attribute must never break: a selection holding
    // a sibling `fn_value` mutator but not the stated one still gets that sibling's mutant. The
    // attribute says which expression a site substitutes; a narrowing flag must not turn it into a
    // way of taking the site's only `fn_value` mutant away, because that shrinks the denominator
    // and raises the score with nothing said about it anywhere.
    let narrowed = mutators(source, "fn_value.zero");

    assert_eq!(narrowed, vec!["fn_value.zero"], "{narrowed:?}");
}

/// A stated value on a `const fn` produces nothing, as every function value does there.
///
/// The guard around the body cannot be called in a const context, so the mutant could not be
/// built whatever its value is. Honouring the attribute here would emit a mutant that fails to
/// compile for a reason that has nothing to do with what the author stated.
#[test]
fn a_stated_value_on_a_const_fn_produces_nothing() {
    assert_eq!(fn_values("#[gamma::value(9)]\nconst fn f() -> u8 { g() }").len(), 0);
}

// ---- Every catalog entry must actually fire. ---------------------------------------------
/// A composite fixture holding at least one construct for every mutator family in the registry.
///
/// One function per shape rather than one dense function, so that a mutator that fails to fire
/// can be diagnosed by reading the single function that was supposed to feed it. Undefined
/// callees and types are deliberate: collection only parses, it never type-checks, so the
/// fixture can name the exact return shapes the `fn_value` family keys on without carrying the
/// machinery to make them real.
const EVERY_FAMILY_FIXTURE: &str = r#"
#[derive(Default)]
enum MyError { #[default] Boom }
fn returns_unit() { do_work(); }
fn returns_bool() -> bool { compute() }
fn returns_signed() -> i32 { compute() }
fn returns_unsigned() -> usize { compute() }
fn returns_float() -> f64 { compute() }
fn returns_nonzero() -> core::num::NonZeroU32 { compute() }
fn returns_string() -> String { compute() }
fn returns_static_str() -> &'static str { compute() }
fn returns_option() -> Option<i32> { compute() }
fn returns_option_ref() -> Option<&'static dyn core::fmt::Debug> { compute() }
fn returns_result() -> Result<i32, MyError> { compute() }
fn returns_result_ref() -> Result<&'static dyn core::fmt::Debug, MyError> { compute() }
fn returns_control_flow() -> core::ops::ControlFlow<u8, bool> { compute() }
fn returns_ordering() -> core::cmp::Ordering { compute() }
fn enum_ops(order: core::cmp::Ordering, flow: core::ops::ControlFlow<u8>, flag: bool) {
    order.is_lt(); order.is_le(); order.is_gt();
    order.is_ge(); order.is_eq(); order.is_ne();
    flow.is_break(); flow.is_continue();
    consume(core::cmp::Ordering::Less);
    consume(core::cmp::Ordering::Equal);
    consume(core::cmp::Ordering::Greater);
    let value: core::ops::ControlFlow<u8, bool> =
        if flag { core::ops::ControlFlow::Break(7) } else { core::ops::ControlFlow::Continue(true) };
}
fn returns_vec() -> Vec<i32> { compute() }
fn returns_tuple() -> (i32, bool) { compute() }
fn returns_custom() -> Custom { compute() }
#[derive(Default)]
struct Defaultable;
fn returns_defaultable() -> Defaultable { compute() }
fn returns_optional_defaultable() -> Option<Defaultable> { compute() }
fn returns_result_defaultable() -> Result<Defaultable, MyError> { compute() }

#[gamma::value(Custom::EMPTY)]
fn returns_a_stated_value() -> Custom { compute() }

fn relational_ops(a: i32, b: i32) -> bool {
    a < b && a <= b && a > b && a >= b && a == b && a != b
}

fn arithmetic_ops(a: i32, b: i32) -> i32 {
    a + b - a * b / a % b
}

fn bitwise_ops(a: i32, b: i32) -> i32 {
    a & b | a ^ b
}

fn shift_ops(a: i32, b: i32) -> i32 {
    (a << b) >> b
}

fn logical_ops(x: bool, y: bool) -> bool {
    x && y || x
}

fn assign_ops(a: &mut i32, b: i32) {
    *a += b;
    *a -= b;
    *a *= b;
    *a /= b;
    *a %= b;
    *a &= b;
    *a |= b;
    *a ^= b;
    *a <<= b;
    *a >>= b;
}

fn cond_op(flag: bool) -> i32 {
    if flag { 1 } else { 2 }
}

fn guard_op(v: i32) -> i32 {
    match v {
        n if n > 0 => n,
        _ => 0,
    }
}

fn arm_op(v: i32) -> i32 {
    match v {
        1 => 10,
        2 => 20,
        _ => 0,
    }
}

fn struct_op() -> C {
    C { a: 1, b: 2, ..Default::default() }
}

fn range_op(n: usize) -> usize {
    let mut t = 0;
    for i in 0..n {
        t += i;
    }
    for j in 0..=n {
        t += j;
    }
    t
}

fn loop_op(v: &[i32]) {
    for x in v {
        if *x == 0 {
            continue;
        }
        if *x == 1 {
            break;
        }
        let _: i32 = loop { break 2; };
    }
}

fn unary_op(a: i32, c: bool) -> i32 {
    let _ = !c;
    -a
}

fn literal_op() -> i32 {
    let _b = true;
    let _s = "hello";
    let _f = 2.5f64;
    let _c = 'a';
    let _y = b'a';
    5
}

fn stmt_op(v: &mut Vec<i32>) {
    let mut a = 0;
    v.push(1);
    a = 2;
    let _ = a;
}

fn expr_op(n: usize) {
    sink(n);
}

fn option_op(flag: bool) {
    let value: Option<u8> = if flag { Some(1) } else { None };
    let _ = value.is_some();
    let _ = value.is_none();
    let _ = value.unwrap_or(2);
    let _ = value.unwrap_or_else(|| 2);
    let _ = value.map_or(2, |item| item);
    let _ = value.map_or_else(|| 2, |item| item);
}

fn result_op(flag: bool) {
    let value: Result<u8, u8> = if flag { Ok(1) } else { Err(2) };
    let _ = value.is_ok();
    let _ = value.is_err();
}

fn try_op(value: Result<u8, MyError>) -> Result<u8, MyError> {
    let item = value?;
    return Ok(item);
}

fn iter_op(v: &[u32], mut w: Vec<u32>) {
    let _ = v.iter().any(|n| *n > 0);
    let _ = v.iter().all(|n| *n > 0);
    let _ = v.iter().min();
    let _ = v.iter().max();
    let _ = v.first();
    let _ = v.last();
    w.sort();
    w.dedup();
    let _ = v.iter().rev().filter(|n| **n > 0).take(2).skip(1).count();
}

fn string_op(s: &str) {
    let _ = s.starts_with("a");
    let _ = s.ends_with("b");
    let _ = s.to_lowercase();
    let _ = s.to_uppercase();
    let _ = s.trim_start();
    let _ = s.trim_end();
}

fn collection_op() {
    let _ = vec![1, 2, 3];
    let _ = [1, 2, 3];
}

fn assign_value_op(mut n: u32) {
    n = n + 1;
    let _ = n;
}

fn local_value() -> i32 { 7 }
fn call_op() -> i32 { local_value() }
fn early_return(flag: bool) -> i32 { if flag { return 7; } 8 }

struct Regex;
impl Regex { fn new(_: &str) -> Result<Self, ()> { Ok(Self) } }
fn regex_op() { let _ = Regex::new("^a+b*[cd]?$"); }
"#;

/// Every entry in `REGISTRY` must produce at least one candidate that is attributed to it.
///
/// This is the one guard the aggregate tests structurally cannot be: a mutator that silently
/// fires zero times is invisible everywhere else. It compiles, it passes
/// `every_mutator_has_a_description`, it passes `registry_names_are_unique`, it shows up in
/// `cargo gamma list mutators` and in the generated documentation tables — and it never produces
/// a mutant. The consequence is the worst failure this tool has: a non-firing entry shrinks the
/// mutant population, which shrinks the denominator, which makes the mutation *score go up*, so a
/// tool whose entire purpose is to tell a user their tests are weaker than they think reports
/// that they are stronger. The same failure hides a mutator that regresses to producing nothing
/// after a refactor of the collectors.
///
/// Because only the single entry under test is selected, every candidate collected is already
/// attributed to it, so `any(mutator == name)` asserts both that something fired and that it is
/// the right thing. There is deliberately no skip-list: an entry that will not fire is either a
/// gap in this fixture (extend the fixture) or a real defect in its collector (report it), and
/// the failure message names the entry, its family and its description so a maintainer can tell
/// the two apart at a glance rather than being told only that "some entry" is broken.
#[test]
fn every_registry_entry_produces_at_least_one_candidate_against_the_composite_fixture() {
    let file = SourceFile::parse("fixture.rs", EVERY_FAMILY_FIXTURE.to_owned()).unwrap();
    let defaults = Defaults::of(&file.ast);

    for mutator in REGISTRY {
        let mut selection = Selection::parse(mutator.name).unwrap();

        // `fn_value.err_with` consumes caller-supplied `Err(...)` payloads and produces nothing
        // until some are named, exactly as it does on the command line.
        if mutator.name == "fn_value.err_with" {
            selection.set_errors(vec!["MyError::Boom".to_owned()]);
        }

        let found = collect_with(&file, &selection, &CfgSet::unconditional(), &defaults);
        let family = mutator.name.split('.').next().unwrap_or(mutator.name);

        assert!(
            found.iter().any(|candidate| candidate.mutator == mutator.name),
            "registry entry `{}` (family `{family}`: {}) fired against nothing in the composite fixture. \
             Either the fixture lacks the syntax this mutator needs — extend `EVERY_FAMILY_FIXTURE` — or the \
             collector has regressed to emitting nothing for it, which silently shrinks the mutant population \
             and inflates the mutation score. Candidates found under this selection: {:?}",
            mutator.name,
            mutator.description,
            found.iter().map(|candidate| candidate.mutator).collect::<Vec<_>>(),
        );
        let definitions = into_definitions(&file, found);
        let assigned = definitions
            .iter()
            .enumerate()
            .map(|(index, definition)| AssignedMutant::new(Ordinal::new(u32::try_from(index + 1).unwrap()), definition))
            .collect::<Vec<_>>();
        let instrumented = instrument(file.text(), &assigned).unwrap();
        syn::parse_file(&instrumented)
            .unwrap_or_else(|cause| panic!("{} produced invalid schema syntax: {cause}\n{instrumented}", mutator.name));
    }
}

/// The identifying fields returned by [`candidate_key`].
///
/// The alias lets [`separately_and_fused`] return both candidate lists without repeating the tuple
/// type.
type CandidateKey = (Range<usize>, &'static str, CompactString, u32, String, Shape);

/// A candidate reduced to the fields that identify it, so two independently produced `Vec`s can be
/// compared without `Candidate` needing `PartialEq` for production code that never asks two of them
/// whether they are equal.
fn candidate_key(candidate: &Candidate) -> CandidateKey {
    (
        candidate.span.clone(),
        candidate.mutator,
        candidate.replacement.clone(),
        candidate.replacement_index,
        candidate.item_path.to_string(),
        candidate.shape,
    )
}

/// The fused pre-pass exists to audit stated values while building collection indexes; it must
/// never produce a different answer. Every family in [`EVERY_FAMILY_FIXTURE`] — including the
/// numeric evidence and import indexes only [`check_stated_and_collect_with`]'s pre-pass builds —
/// is selected here, so the candidate pass reads the same indexes [`collect_with`] would have
/// built separately.
///
/// Both sides are compared through [`candidate_key`] rather than by ordering the raw `Vec`s: both
/// already come out of [`finish`](super::traversal) sorted by the same span-then-mutator-then-index
/// rule, so the two lists line up position for position without this test inventing an ordering of
/// its own.
#[test]
fn the_fused_pass_produces_the_same_candidates_as_check_stated_then_collect_with() {
    let file = SourceFile::parse("fixture.rs", EVERY_FAMILY_FIXTURE.to_owned()).unwrap();
    let selection = {
        let names = REGISTRY.iter().map(|mutator| mutator.name).collect::<Vec<_>>().join(",");
        let mut selection = Selection::parse(&names).unwrap();
        selection.set_errors(vec!["MyError::Boom".to_owned()]);
        selection
    };
    let cfg = CfgSet::unconditional();
    let defaults = Defaults::of(&file.ast);

    check_stated(&file).expect("the composite fixture states nothing that cannot be honoured");
    let separately = collect_with(&file, &selection, &cfg, &defaults);
    let fused = check_stated_and_collect_with(&file, &selection, &cfg, &defaults).expect("the composite fixture has no fault to report");
    let definitions = into_definitions(&file, fused.clone());
    let assigned = definitions
        .iter()
        .enumerate()
        .map(|(index, definition)| AssignedMutant::new(Ordinal::new(u32::try_from(index + 1).unwrap()), definition))
        .collect::<Vec<_>>();
    let instrumented = instrument(file.text(), &assigned).unwrap();
    syn::parse_file(&instrumented).unwrap_or_else(|cause| panic!("full registry schema is invalid: {cause}\n{instrumented}"));

    assert!(
        !fused.is_empty(),
        "the fixture is expected to produce candidates under the full registry selection"
    );
    assert_eq!(
        fused.len(),
        separately.len(),
        "the fused pass must offer as many candidates as the two separate passes would"
    );

    let separately: Vec<_> = separately.iter().map(candidate_key).collect();
    let fused: Vec<_> = fused.iter().map(candidate_key).collect();

    assert_eq!(
        fused, separately,
        "the fused pass must offer exactly the candidates the two separate passes would, in the same order"
    );
}

/// The fault the fused pass reports for a misplaced or malformed stated value must be the one
/// [`check_stated`] alone would have reported, in the same wording — a caller switching to the
/// fused entry point must never see its error messages, or its decision to stop before collecting
/// any candidates, change.
#[test]
fn the_fused_pass_reports_the_same_fault_as_check_stated_and_collects_nothing() {
    let source = "#[gamma::value(0)]\n#[gamma::value(1)]\nfn f() -> u32 { 2 }";
    let file = SourceFile::parse("fixture.rs", source.to_owned()).unwrap();
    let selection = Selection::parse("arith.add_to_sub").unwrap();
    let cfg = CfgSet::unconditional();
    let defaults = Defaults::of(&file.ast);

    let expected = check_stated(&file).expect_err("the fixture states two values on one item");
    let actual = check_stated_and_collect_with(&file, &selection, &cfg, &defaults)
        .expect_err("the fused pass must reject what check_stated alone rejects");

    assert_eq!(
        actual.to_string(),
        expected.to_string(),
        "the fused pass must report the identical fault check_stated would have reported alone"
    );
    for error in [expected, actual] {
        let parts = error.into_parts();
        assert_eq!(
            parts.cause.as_deref().and_then(|cause| cause.downcast_ref::<StatedValueError>()),
            Some(&StatedValueError::Duplicated),
            "both public entry points preserve the typed stated-value fault"
        );
    }
}

/// Runs both entry points over one fixture and returns their candidates side by side, reduced to
/// the fields that identify each.
///
/// Written once rather than per fixture because the invariant the tests below check is always the
/// same one: the pre-pass the fused entry point runs must not learn anything the pass
/// [`collect_with`] runs internally would not, or the two disagree about which guesses an active
/// site is entitled to.
fn separately_and_fused(source: &str, ops: &str, cfg: &CfgSet) -> (Vec<CandidateKey>, Vec<CandidateKey>) {
    let file = SourceFile::parse("fixture.rs", source.to_owned()).unwrap();
    let selection = Selection::parse(ops).unwrap();
    let defaults = Defaults::of(&file.ast);

    let separately = collect_with(&file, &selection, cfg, &defaults);
    let fused = check_stated_and_collect_with(&file, &selection, cfg, &defaults).expect("the fixture has no fault to report");

    (
        separately.iter().map(candidate_key).collect(),
        fused.iter().map(candidate_key).collect(),
    )
}

/// Code the selected build strips is not code either pass may learn from, and the two passes must
/// strip exactly the same code.
///
/// The gate is written twice — once in `indexes::Walk`'s own visitor, which `collect_with` drives,
/// and once in `phase_one::PhaseOne`'s, which the fused entry point drives — so the two can drift
/// apart with nothing else noticing. The fixture makes such a drift visible in the candidates
/// rather than only in the indexes: `count` is a number in the active struct and a `String` in the
/// inactive one, so whichever side indexed the inactive field would demote the name to unknown and
/// withhold the perturbation the active site is entitled to.
///
/// An enforced set is essential — [`CfgSet::unconditional`] answers every predicate `true`, so
/// nothing would be stripped and the fixture would test nothing.
#[test]
fn the_fused_pass_strips_the_same_inactive_code_the_separate_passes_do() {
    let source = r#"
        struct Inactive {
            #[cfg(windows)]
            count: String,
        }

        struct Active {
            count: u32,
        }

        #[cfg(windows)]
        const LIMIT: &str = "not built";

        const LIMIT: u32 = 1;

        fn f(record: &Active) -> u32 {
            record.count + LIMIT
        }
    "#;
    let cfg = CfgSet::parse("unix\n");

    let (separately, fused) = separately_and_fused(source, "expr.increment,expr.decrement,arith.add_to_sub", &cfg);

    assert!(!fused.is_empty(), "the fixture is expected to produce candidates");
    assert_eq!(
        fused, separately,
        "the fused pass must strip exactly what the separate passes strip"
    );
}

/// A field-level gate applies before the stated-value audit sees the field's attributes.
#[test]
fn the_fused_pass_does_not_audit_stated_values_on_inactive_fields() {
    let source = r"
        struct Record {
            #[cfg(windows)]
            #[gamma::value(not a valid value)]
            count: u32,
            active: u32,
        }

        fn f(record: &Record) -> u32 {
            record.active + 1
        }
    ";
    let file = SourceFile::parse("fixture.rs", source.to_owned()).unwrap();
    let selection = Selection::parse("arith.add_to_sub").unwrap();
    let cfg = CfgSet::parse("unix\n");
    let defaults = Defaults::of_in(&file.ast, &cfg);

    let candidates = check_stated_and_collect_with(&file, &selection, &cfg, &defaults)
        .expect("a malformed stated value on an inactive field is outside the selected build");

    assert!(!candidates.is_empty(), "the active function still supplies a candidate");
}

/// The collector offers no mutant in test code, so neither pass may draw evidence from it. This is
/// the case `CfgSet::holds_for` alone got wrong: `cfg(test)` *holds* for the instrumented build,
/// so a pre-pass reading it indexed the helper below while the collector skipped it, and the
/// guesses made about the active `count` were drawn from a struct the measured code has nothing to
/// do with.
///
/// No enforced set is needed here, because the test gate is decided without consulting whether
/// predicates are enforced at all — which is also why this fixture was wrong for every caller that
/// passes an unconditional set.
#[test]
fn the_fused_pass_strips_the_same_test_gated_code_the_separate_passes_do() {
    let source = r#"
        #[cfg(test)]
        mod tests {
            struct Helper {
                count: String,
            }

            const LIMIT: &str = "fixture";
        }

        struct Active {
            count: u32,
        }

        const LIMIT: u32 = 1;

        fn f(record: &Active) -> u32 {
            record.count + LIMIT
        }
    "#;
    let cfg = CfgSet::unconditional();

    let (separately, fused) = separately_and_fused(source, "expr.increment,expr.decrement,arith.add_to_sub", &cfg);

    assert!(!fused.is_empty(), "the fixture is expected to produce candidates");
    assert_eq!(
        fused, separately,
        "the fused pass must strip exactly what the separate passes strip"
    );
}

/// Conditional compilation inside a body is written on statements and locals, which no item
/// visitor reaches — so this is the level the two visitors are most likely to drift apart at, and
/// the level `indexes_in`'s own unit tests pin against the collector's rule.
#[test]
fn the_fused_pass_strips_the_same_inactive_statements_the_separate_passes_do() {
    let source = r"
        fn f(data: &[u8]) -> usize {
            #[cfg(windows)]
            let _ = 1 < only_on_windows;

            let count: usize = 1;

            count + data.len()
        }
    ";
    let cfg = CfgSet::parse("unix\n");

    let (separately, fused) = separately_and_fused(source, "expr.increment,expr.decrement,arith.add_to_sub", &cfg);

    assert!(!fused.is_empty(), "the fixture is expected to produce candidates");
    assert_eq!(
        fused, separately,
        "the fused pass must strip exactly what the separate passes strip"
    );
}

/// Every stated value the two channels accept has to reach a candidate, or the attribute is a hint
/// that reads as working and measures nothing — the failure the `const fn` and empty-body
/// rejections in `stated::check` exist to make impossible.
///
/// Every position in which a function is written is covered, because a gate applied to `ItemFn`
/// alone would leave methods and trait methods silent.
#[test]
fn every_accepted_stated_value_emits_a_candidate() {
    let sources = [
        "#[gamma::value(7)]\nfn f() -> u32 { 1 }",
        "struct S;\nimpl S {\n#[gamma::value(7)]\nfn f(&self) -> u32 { 1 }\n}",
        "trait T {\n#[gamma::value(7)]\nfn f(&self) -> u32 { 1 }\n}",
    ];

    for source in sources {
        let file = SourceFile::parse("fixture.rs", source.to_owned()).unwrap();

        check_stated(&file).unwrap_or_else(|error| panic!("`{source}` states a value on a function: {error}"));

        let found = candidates(source, "fn_value.stated");

        assert_eq!(
            found.iter().map(|candidate| candidate.replacement.as_str()).collect::<Vec<_>>(),
            vec!["7"],
            "`{source}` states a value that must become a mutant"
        );
    }
}

/// The converse of the test above: the two positions collection returns from before it reads a
/// stated value emit nothing, which is exactly why `stated::check` refuses the attribute there.
/// If either of these ever started producing a candidate, that refusal would have become wrong.
#[test]
fn the_positions_a_stated_value_is_refused_on_emit_no_candidate() {
    for source in ["#[gamma::value(7)]\nconst fn f() -> u32 { 1 }", "#[gamma::value(())]\nfn f() {}"] {
        assert!(
            candidates(source, "fn_value.stated").is_empty(),
            "`{source}` must emit nothing, which is what makes refusing the attribute correct"
        );

        let file = SourceFile::parse("fixture.rs", source.to_owned()).unwrap();

        let _rejected = check_stated(&file).expect_err("an inert position must be reported rather than silently ignored");
    }
}

#[test]
fn assignment_candidates_do_not_depend_on_unrelated_type_names() {
    for source in [
        "struct State { value: std::time::Instant }
         struct Counter;
         impl std::ops::AddAssign<i32> for Counter { fn add_assign(&mut self, _: i32) {} }
         impl std::ops::MulAssign<i32> for Counter { fn mul_assign(&mut self, _: i32) {} }
         fn target() { let mut value = Counter; value += 2; }",
        "use std::time::Instant as Clock;
         fn target(raw: &mut i32) {
             type Clock = i32;
             let value: &mut Clock = raw;
             *value += 2;
         }",
        "type Clock = std::time::Instant;
         fn target(raw: &mut i32) {
             type Clock = i32;
             let value: &mut Clock = raw;
             *value += 2;
         }",
        "struct Clock;
         type Ref<'a, T> = &'a mut T;
         fn target(mut raw: &mut i32) {
             use core::primitive::i32 as Clock;
             let value: &mut Ref<'_, Clock> = &mut raw;
             **value += 2;
         }",
    ] {
        let found = candidates(source, "assign.add_to_mul");
        let replacements = found.iter().map(|candidate| candidate.mutator).collect::<Vec<_>>();
        assert_eq!(replacements, ["assign.add_to_mul"], "{source}: {found:?}");
    }
}
