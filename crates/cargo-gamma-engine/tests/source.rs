// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

use cargo_gamma_engine::cfg::CfgSet;
use cargo_gamma_engine::ops::collect::{
    Candidate, Defaults, Shape, check_stated_and_collect_with, collect, collect_identities, collect_with, into_definitions,
};
use cargo_gamma_engine::ops::registry::Selection;
use cargo_gamma_engine::parse::nesting::{CHAIN_FACTOR, NESTING_LIMIT};
use cargo_gamma_engine::parse::{SourceFile, exceeds_nesting_limit};
use cargo_gamma_engine::schema::{AssignedMutant, Ordinal, instrument, instrument_with_guards};

#[test]
fn campaign_collection_counts_identical_edits_from_different_mutators_once() {
    let file = SourceFile::parse("src/lib.rs", "pub fn value() -> i32 { 0 }".into()).unwrap();
    let narrow = collect(&file, &Selection::parse("literal.int_to_one").unwrap());
    assert_eq!(narrow.len(), 1);
    let all = Selection::parse("all").unwrap();
    let ordinary = collect(&file, &all);
    let same_edit = |candidate: &&Candidate| candidate.span == narrow[0].span && candidate.replacement == narrow[0].replacement;
    assert_eq!(ordinary.iter().filter(same_edit).count(), 1);
}

#[test]
fn identity_discovery_retains_narrow_selection_ids() {
    let file = SourceFile::parse("src/lib.rs", "pub fn value() -> i32 { 0 }".into()).unwrap();
    let narrow = collect(&file, &Selection::parse("literal.int_to_one").unwrap());
    assert_eq!(narrow.len(), 1);
    let all = Selection::parse("all").unwrap();
    let same_edit = |candidate: &&Candidate| candidate.span == narrow[0].span && candidate.replacement == narrow[0].replacement;
    let identities = collect_identities(&file, &all);
    assert!(identities.iter().filter(same_edit).count() > 1);
    let expected = into_definitions(&file, narrow)[0].id.clone();
    let actual = into_definitions(&file, identities)
        .into_iter()
        .find(|candidate| candidate.mutator.as_ref() == "literal.int_to_one")
        .unwrap();
    assert_eq!(actual.id, expected);
}

#[test]
fn identity_discovery_still_deduplicates_replacements_within_each_mutator() {
    let file = SourceFile::parse("src/lib.rs", "pub fn value() -> core::result::Result<u8, u8> { Ok(1) }".into()).unwrap();
    let mut all = Selection::parse("all").unwrap();
    all.set_errors(vec!["7".into(), "7".into()]);
    let identities = collect_identities(&file, &all);
    let errors = identities
        .iter()
        .filter(|candidate| candidate.replacement.contains("Err(7)"))
        .collect::<Vec<_>>();
    assert!(!errors.is_empty());
    for candidate in &errors {
        assert_eq!(
            errors
                .iter()
                .filter(|other| {
                    other.span == candidate.span && other.mutator == candidate.mutator && other.replacement == candidate.replacement
                })
                .count(),
            1
        );
    }
}

#[test]
fn infallible_try_integer_ranges_and_adjacent_guards() {
    let source = r"
        use core::convert::TryFrom;
        fn widening(value: u32) -> Option<u64> { u64::try_from(value).ok()?; None }
        fn signed(value: i32) -> Option<i64> { i64::try_from(value).ok()?; None }
        fn unsigned_to_signed(value: u32) -> Option<i64> { i64::try_from(value).ok()?; None }
        type Small = u8;
        type Large = u64;
        fn aliases(value: Small) -> Option<Large> { Large::try_from(value).ok()?; None }
        fn result(value: u8) -> Result<u64, core::convert::Infallible> {
            let result = u64::try_from(value)?;
            Ok(result)
        }
        fn guarded(value: usize) -> Option<u8> {
            if value >= 256 { return None; }
            let result = u8::try_from(value).ok()?;
            Some(result)
        }
        fn inclusive(value: usize) -> Option<u8> {
            if value > 255 { return None; }
            let result = u8::try_from(value).ok()?;
            Some(result)
        }
        fn narrowing(value: u64) -> Option<u32> { u32::try_from(value).ok()?; None }
        fn negative(value: i8) -> Option<u64> { u64::try_from(value).ok()?; None }
        fn signed_boundary(value: u32) -> Option<i32> { i32::try_from(value).ok()?; None }
        fn off_by_one(value: usize) -> Option<u8> {
            if value > 256 { return None; }
            let result = u8::try_from(value).ok()?;
            Some(result)
        }
        fn changed(mut value: usize) -> Option<u8> {
            if value >= 256 { return None; }
            value = 256;
            let result = u8::try_from(value).ok()?;
            Some(result)
        }
    ";
    let file = SourceFile::parse("subject.rs", source.into()).unwrap();
    let cfg = CfgSet::parse("target_pointer_width=\"64\"");
    let defaults = Defaults::of_source_in(file.ast(), &cfg, "subject.rs");
    let definitions = into_definitions(
        &file,
        collect_with(&file, &Selection::parse("try.propagate_to_unwrap").unwrap(), &cfg, &defaults),
    );
    let remaining: Vec<_> = definitions.iter().map(|definition| definition.site.original.as_str()).collect();
    assert_eq!(
        remaining,
        [
            "u32::try_from(value).ok()?",
            "u64::try_from(value).ok()?",
            "i32::try_from(value).ok()?",
            "u8::try_from(value).ok()?",
            "u8::try_from(value).ok()?",
        ]
    );
}

#[test]
fn infallible_try_array_and_slice_access_requires_real_bounds() {
    let source = r"
        fn array(values: &[u8; 3]) -> Option<&u8> {
            values.get(2)?;
            values.first()?;
            values.last()?;
            values.get(3)?;
            None
        }
        fn empty(values: &[u8; 0]) -> Option<&u8> { values.first()?; values.last() }
        fn guarded(values: &[u8], index: usize) -> Option<&u8> {
            if index >= values.len() { return None; }
            let result = values.get(index)?;
            Some(result)
        }
        fn reverse_guard(values: &mut [u8], index: usize) -> Option<&mut u8> {
            if values.len() <= index { return None; }
            let result = values.get_mut(index)?;
            Some(result)
        }
        fn weak(values: &[u8], index: usize) -> Option<&u8> {
            if index > values.len() { return None; }
            let result = values.get(index)?;
            Some(result)
        }
        fn changed(values: &[u8], mut index: usize) -> Option<&u8> {
            if index >= values.len() { return None; }
            index = values.len();
            let result = values.get(index)?;
            Some(result)
        }
        fn utf8(text: &str, index: usize) -> Option<&str> {
            if index >= text.len() { return None; }
            let result = text.get(index..)?;
            Some(result)
        }
    ";
    let file = SourceFile::parse("subject.rs", source.into()).unwrap();
    let definitions = into_definitions(&file, collect(&file, &Selection::parse("try.propagate_to_unwrap").unwrap()));
    let remaining: Vec<_> = definitions.iter().map(|definition| definition.site.original.as_str()).collect();
    assert_eq!(
        remaining,
        [
            "values.get(3)?",
            "values.first()?",
            "values.get(index)?",
            "values.get(index)?",
            "text.get(index..)?"
        ]
    );
}

#[test]
fn infallible_try_guards_require_a_guaranteed_active_return() {
    for (attributes, omitted) in [
        ("", true),
        ("#[cfg(all())]", true),
        ("#[cfg(any())]", false),
        ("#[cfg(version(\"1.80\"))]", false),
        ("#[cfg_attr(all(), cfg(all()))]", true),
        ("#[cfg_attr(any(), cfg(any()))]", true),
        ("#[cfg_attr(all(), cfg(any()))]", false),
        ("#[cfg_attr(version(\"1.80\"), cfg(any()))]", false),
    ] {
        for (parameters, guard, operation, result) in [
            ("values: &[u8], index: usize", "index >= values.len()", "values.get(index)", "&u8"),
            ("value: usize", "value >= 256", "u8::try_from(value).ok()", "u8"),
        ] {
            for on_return in [false, true] {
                let (guard_attributes, return_attributes) = if on_return { ("", attributes) } else { (attributes, "") };
                let source = format!(
                    "use core::convert::TryFrom;
                 fn lookup({parameters}) -> Option<{result}> {{
                     {guard_attributes} if {guard} {{ {return_attributes} return None; }}
                     let result = {operation}?;
                     let result = {operation}?;
                     Some(result)
                 }}"
                );
                let file = SourceFile::parse("subject.rs", source).unwrap();
                let cfg = CfgSet::parse("target_pointer_width=\"64\"");
                let defaults = Defaults::of_source_in(file.ast(), &cfg, "subject.rs");
                let definitions = into_definitions(
                    &file,
                    collect_with(&file, &Selection::parse("try.propagate_to_unwrap").unwrap(), &cfg, &defaults),
                );
                let occurrences = definitions.iter().map(|definition| definition.occurrence).collect::<Vec<_>>();
                assert_eq!(occurrences, if omitted { vec![1] } else { vec![0, 1] }, "{attributes}: {operation}");
            }
        }
    }
}

#[test]
fn infallible_try_retains_custom_operations_and_unresolved_traits() {
    for source in [
        "trait TryFrom { fn try_from(value: u8) -> Result<u64, ()>; }
         impl TryFrom for u64 { fn try_from(_: u8) -> Result<u64, ()> { Err(()) } }
         fn f(value: u8) -> Option<u64> { u64::try_from(value).ok()?; None }",
        "use unknown::TryFrom;
         fn f(value: u8) -> Option<u64> { u64::try_from(value).ok()?; None }",
        "mod core { pub mod convert {
             pub trait TryFrom { fn try_from(value: u8) -> Result<u64, ()>; }
             impl TryFrom for u64 { fn try_from(_: u8) -> Result<u64, ()> { Err(()) } }
         } }
         use core::convert::TryFrom;
         fn f(value: u8) -> Option<u64> { u64::try_from(value).ok()?; None }",
        "use core::convert::TryFrom;
         struct u64;
         impl TryFrom<u8> for u64 {
             type Error = ();
             fn try_from(_: u8) -> Result<Self, ()> { Err(()) }
         }
         fn f(value: u8) -> Option<u64> { u64::try_from(value).ok()?; None }",
        "use core::convert::TryFrom;
         type Scalar = u16;
         fn f(value: Scalar) -> Option<u8> {
             type Scalar = u8;
             u8::try_from(value).ok()?;
             None
         }",
        "fn f(value: u8) -> Option<u64> { u64::try_from(value).ok()?; None }",
        "trait Access { fn get(&self, index: usize) -> Option<&u8>; }
         impl Access for [u8; 3] { fn get(&self, _: usize) -> Option<&u8> { None } }
         fn f(values: &[u8; 3]) -> Option<&u8> { values.get(0)?; None }",
        "use unknown::Access;
         fn f(values: &[u8; 3]) -> Option<&u8> { values.get(0)?; None }",
        "#[transform]
         fn f(values: &[u8; 3]) -> Option<&u8> { values.get(0)?; None }",
        "struct Custom;
         impl Custom { fn len(&self) -> usize { 3 } fn get(&self, _: usize) -> Option<&u8> { None } }
         fn f(values: &Custom, index: usize) -> Option<&u8> {
             if index >= values.len() { return None; }
             let value = values.get(index)?;
             Some(value)
         }",
    ] {
        let file = SourceFile::parse("subject.rs", source.into()).unwrap();
        assert_eq!(
            collect(&file, &Selection::parse("try.propagate_to_unwrap").unwrap()).len(),
            1,
            "{source}"
        );
    }
}

#[test]
fn infallible_try_retains_block_local_test_only_method_providers() {
    let cfg = CfgSet::parse("");
    for (gate, retained) in [
        ("", true),
        ("#[cfg(test)]", true),
        ("#[cfg_attr(all(), cfg(test))]", true),
        ("#[cfg(any())]", false),
    ] {
        let file = SourceFile::parse(
            "subject.rs",
            format!(
                "fn f(values: &[u8; 1]) -> Option<&u8> {{
                    {gate} trait Access {{ fn first(&self) -> Option<&u8>; }}
                    {gate} impl Access for [u8; 1] {{ fn first(&self) -> Option<&u8> {{ None }} }}
                    let value = values.first()?;
                    Some(value)
                }}"
            ),
        )
        .unwrap();
        let defaults = Defaults::of_in(file.ast(), &cfg);
        let definitions = collect_with(&file, &Selection::parse("try.propagate_to_unwrap").unwrap(), &cfg, &defaults);
        assert_eq!(definitions.len(), usize::from(retained), "{gate}");
    }
}

#[test]
fn infallible_try_guard_facts_do_not_cross_skipped_or_deferred_code() {
    for middle in [
        "let index = values.len();",
        "#[gamma::skip] let index = values.len();",
        "change(&mut index);",
    ] {
        let source = format!(
            "fn f(values: &[u8], mut index: usize) -> Option<&u8> {{
                if index >= values.len() {{ return None; }}
                {middle}
                let result = values.get(index)?;
                Some(result)
            }}"
        );
        let file = SourceFile::parse("subject.rs", source).unwrap();
        assert_eq!(
            collect(&file, &Selection::parse("try.propagate_to_unwrap").unwrap()).len(),
            1,
            "{middle}"
        );
    }
    let file = SourceFile::parse(
        "subject.rs",
        "fn f(values: &mut Vec<u8>, index: usize) -> Option<u8> {
            if index >= values.len() { return None; }
            let deferred = || { let result = values.get(index)?; Some(*result) };
            deferred()
        }"
        .into(),
    )
    .unwrap();
    assert_eq!(collect(&file, &Selection::parse("try.propagate_to_unwrap").unwrap()).len(), 1);
}

#[test]
fn infallible_try_omissions_preserve_later_occurrences_for_every_selection() {
    let file = SourceFile::parse(
        "subject.rs",
        "fn f(values: &mut Vec<u8>, index: usize) -> Option<u8> {
            if index >= values.len() { return None; }
            let result = values.get(index)?;
            values.clear();
            let result = values.get(index)?;
            Some(*result)
        }"
        .into(),
    )
    .unwrap();
    for selection in [Selection::default_preset(), Selection::parse("try.propagate_to_unwrap").unwrap()] {
        let definitions = into_definitions(&file, collect(&file, &selection));
        let remaining: Vec<_> = definitions
            .iter()
            .filter(|definition| definition.mutator.as_ref() == "try.propagate_to_unwrap")
            .collect();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].occurrence, 1);
    }
}

#[test]
fn infallible_try_pointer_width_uses_target_and_retains_unknown_width() {
    let file = SourceFile::parse(
        "subject.rs",
        "use core::convert::TryFrom;
         fn f(bytes: &[u8]) -> Option<u32> { u32::try_from(bytes.len()).ok()?; None }"
            .into(),
    )
    .unwrap();
    for (cfg, expected) in [
        (CfgSet::parse("target_pointer_width=\"32\""), 0),
        (CfgSet::parse("target_pointer_width=\"64\""), 1),
        (CfgSet::unconditional(), 1),
    ] {
        let defaults = Defaults::of_source_in(file.ast(), &cfg, "subject.rs");
        assert_eq!(
            collect_with(&file, &Selection::parse("try.propagate_to_unwrap").unwrap(), &cfg, &defaults).len(),
            expected
        );
    }
}

#[test]
fn returned_struct_array_mutations_keep_guards_outside_the_promoted_borrow() {
    use syn::visit::{self, Visit};

    #[derive(Default)]
    struct Guards {
        borrowed: bool,
        count: usize,
    }
    impl<'ast> Visit<'ast> for Guards {
        fn visit_expr_reference(&mut self, i: &'ast syn::ExprReference) {
            let previous = self.borrowed;
            self.borrowed = true;
            visit::visit_expr_reference(self, i);
            self.borrowed = previous;
        }
        fn visit_expr_call(&mut self, i: &'ast syn::ExprCall) {
            if let syn::Expr::Path(path) = &*i.func
                && path.path.segments.first().is_some_and(|name| name.ident == "gamma_rt")
            {
                assert!(!self.borrowed, "a runtime guard would prevent constant promotion");
                self.count += 1;
            }
            visit::visit_expr_call(self, i);
        }
    }

    let file = SourceFile::parse(
        "subject.rs",
        "struct Entry { name: &'static str, id: usize }
         struct Host;
         impl Host { fn declarations(&self) -> &[Entry] {
             &[Entry { name: \"first\", id: 1 }, Entry { name: \"second\", id: 2 }]
         } }"
        .into(),
    )
    .unwrap();
    let definitions = into_definitions(
        &file,
        collect(
            &file,
            &Selection::parse("literal.str_to_empty,literal.int_increment,collection.reverse_array").unwrap(),
        ),
    );
    assert!(definitions.iter().any(|m| m.mutator.as_ref() == "collection.reverse_array"));
    assert!(
        definitions
            .iter()
            .any(|m| m.site.original == "\"first\"" && m.replacement == "\"\"")
    );
    assert!(definitions.iter().any(|m| m.site.original == "1" && m.replacement == "2"));
    let assigned = definitions
        .iter()
        .enumerate()
        .map(|(index, definition)| {
            AssignedMutant::from_parts(
                Ordinal::new(u32::try_from(index + 1).unwrap()),
                definition.span(),
                &definition.replacement,
                definition.shape,
            )
        })
        .collect::<Vec<_>>();
    let rendered = instrument(file.text(), &assigned).unwrap();
    let mut guards = Guards::default();
    guards.visit_file(&syn::parse_file(&rendered).unwrap());
    assert_eq!(guards.count, definitions.len());
}

#[test]
fn returned_lookup_table_schema_size_scales_with_sites_instead_of_aggregate_copies() {
    let sizes: &[usize] = if cfg!(miri) { &[8, 16, 32] } else { &[128, 256, 512, 1024, 2048] };
    let selection = Selection::parse("literal.int_increment").unwrap();
    let mut previous_size = None;
    for &size in sizes {
        let source = format!(
            "struct Entry {{ id: u32 }} fn table() -> &'static [Entry] {{ &[{}] }}",
            vec!["Entry { id: 123456 }"; size].join(",")
        );
        let file = SourceFile::parse("subject.rs", source).unwrap();
        let definitions = into_definitions(&file, collect(&file, &selection));
        assert_eq!(definitions.len(), size);
        let assigned = definitions
            .iter()
            .enumerate()
            .map(|(index, definition)| {
                AssignedMutant::from_parts(
                    Ordinal::new(u32::try_from(index + 1).unwrap()),
                    definition.span(),
                    &definition.replacement,
                    definition.shape,
                )
            })
            .collect::<Vec<_>>();
        let (rendered, guards) = instrument_with_guards(file.text(), &assigned).unwrap();
        assert_eq!(guards.len(), size);
        // Generous regression headroom, not a product limit: reject excessive output per input byte.
        assert!(
            rendered.len() < file.text().len() * 128,
            "{size} sites produced {} bytes",
            rendered.len()
        );
        if let Some(previous) = previous_size {
            // Doubling sites must not reveal aggregate copying or similarly super-linear growth.
            assert!(
                rendered.len() < previous * 3,
                "doubling sites grew {previous} bytes to {}",
                rendered.len()
            );
        }
        previous_size = Some(rendered.len());
    }
}

#[test]
fn returned_lookup_table_schema_size_stays_bounded_with_a_long_macro_prefix_in_the_source() {
    let size = if cfg!(miri) { 64 } else { 512 };
    let source = format!(
        "const _: &str = \"__gamma_promoted{}\"; fn table() -> &'static [usize] {{ &[{}] }}",
        "_".repeat(size),
        vec!["7"; size].join(",")
    );
    let spans = source.match_indices('7').map(|(start, _)| start..start + 1).collect::<Vec<_>>();
    let assigned = spans
        .iter()
        .enumerate()
        .map(|(index, span)| AssignedMutant::from_parts(Ordinal::new(u32::try_from(index + 1).unwrap()), span, "8", Shape::Expr))
        .collect::<Vec<_>>();
    let (rendered, guards) = instrument_with_guards(&source, &assigned).unwrap();
    assert_eq!(guards.len(), size);
    // The same generous ratio rejects prefix growth that cancels the source-sharing savings.
    assert!(
        rendered.len() < source.len() * 128,
        "{size} sites produced {} bytes from {} source bytes",
        rendered.len(),
        source.len()
    );
}

#[test]
fn borrowed_boolean_fields_are_not_negated_as_values() {
    let file = SourceFile::parse(
        "subject.rs",
        "struct State { active: bool }
         fn f(state: &mut State) { let input = ForeignInput { active: &mut state.active }; }"
            .into(),
    )
    .unwrap();
    assert!(collect(&file, &Selection::parse("bool_expr.negate").unwrap()).is_empty());
}

#[test]
fn borrowed_fields_keep_unknown_custom_negation() {
    let file = SourceFile::parse(
        "subject.rs",
        "struct State { active: bool }
         struct Custom;
         static OTHER: Custom = Custom;
         impl<'a> std::ops::Not for &'a Custom {
             type Output = &'a Custom;
             fn not(self) -> Self::Output { &OTHER }
         }
         fn f(value: Custom) { let input = ForeignInput { active: &value }; }"
            .into(),
    )
    .unwrap();
    let found = collect(&file, &Selection::parse("bool_expr.negate").unwrap());
    assert!(found.iter().any(|candidate| file.slice(&candidate.span) == "&value"));
}

#[test]
fn enum_break_defaults_require_a_default_implementation() {
    for (prefix, expected) in [("", 0), ("#[derive(Default)]", 3)] {
        let default_variant = if prefix.is_empty() { "" } else { "#[default]" };
        let source = format!(
            "{prefix} enum End {{ {default_variant} Done, Failed(u8), Tag {{ empty: bool }} }}
             fn f(flag: bool) {{ let end = loop {{
                 if flag {{ break End::Failed(1); }}
                 if flag {{ break End::Tag {{ empty: true }}; }}
                 break End::Done;
             }}; }}"
        );
        let file = SourceFile::parse("subject.rs", source).unwrap();
        let cfg = CfgSet::unconditional();
        let defaults = Defaults::of_in(file.ast(), &cfg);
        assert_eq!(
            collect_with(&file, &Selection::parse("loop.break_value_default").unwrap(), &cfg, &defaults).len(),
            expected
        );
    }
}

#[test]
fn method_absence_uses_the_bound_source_identity() {
    for (extra, expected) in [
        ("", 0),
        ("impl crate::reader::Reader { pub fn skip(&self, _: usize) -> bool { true } }", 1),
        (
            "pub struct Reader; impl Reader { pub fn skip(&self, _: usize) -> bool { true } }",
            0,
        ),
        ("provide_methods!();", 1),
        ("impl foreign::Extension for crate::reader::Reader {}", 1),
        ("mod missing;", 1),
        (
            "fn register() { impl crate::reader::Reader { fn skip(&self, _: usize) -> bool { true } } }",
            1,
        ),
        (
            "use crate::reader::Reader as Alias; impl Alias { fn skip(&self, _: usize) -> bool { true } }",
            1,
        ),
        ("impl crate::reader::Reader { #[custom] fn expand(&self) {} }", 1),
    ] {
        let cfg = CfgSet::unconditional();
        let sources = [
            ("lib.rs", "", "mod reader; mod consumer; mod extra;"),
            (
                "reader.rs",
                "reader",
                "pub struct Reader; impl Reader { pub fn take(&self, _: usize) -> bool { true } }",
            ),
            (
                "consumer.rs",
                "consumer",
                "use crate::reader::Reader; fn f(reader: Reader) { reader.take(1); }",
            ),
            ("extra.rs", "extra", extra),
        ];
        let files = sources
            .iter()
            .map(|(path, _, source)| SourceFile::parse(*path, (*source).into()).unwrap())
            .collect::<Vec<_>>();
        let mut defaults = Defaults::default();
        for file in &files {
            defaults.absorb(Defaults::of_source_in(file.ast(), &cfg, file.path().as_str()));
        }

        defaults.bind_sources(
            &sources
                .iter()
                .map(|(path, module, _)| {
                    (
                        (*path).into(),
                        "lib.rs".into(),
                        if module.is_empty() { Vec::new() } else { vec![(*module).into()] },
                    )
                })
                .collect::<Vec<_>>(),
        );
        assert_eq!(
            collect_with(&files[2], &Selection::parse("iter.take_to_skip").unwrap(), &cfg, &defaults).len(),
            expected,
            "{extra}"
        );
    }
}

#[test]
fn default_breaks_preserve_bounded_generics_and_defaultable_references() {
    for (source, expected) in [
        ("fn f<T>(value: T) { let end = loop { break value; }; }", 0),
        ("fn f<T: Default>(value: T) { let end = loop { break value; }; }", 1),
        ("fn f<T: foreign::Bound>(value: T) { let end = loop { break value; }; }", 1),
        ("fn f(value: &mut bool) { let end = loop { break value; }; }", 0),
        ("fn f(value: &mut [u8]) { let end = loop { break value; }; }", 1),
        ("fn f(value: &str) { let end = loop { break value; }; }", 1),
        (
            "fn f<T>() { #[derive(Default)] struct T; let value = T; let end = loop { break value; }; }",
            1,
        ),
        (
            "struct End; struct Default; impl Default { fn default() -> End { End } }
          fn f(value: End) { let end = loop { break value; }; }",
            1,
        ),
    ] {
        let file = SourceFile::parse("subject.rs", source.into()).unwrap();
        let cfg = CfgSet::unconditional();
        let defaults = Defaults::of_in(file.ast(), &cfg);
        assert_eq!(
            collect_with(&file, &Selection::parse("loop.break_value_default").unwrap(), &cfg, &defaults).len(),
            expected,
            "{source}"
        );
    }
}

#[test]
fn range_shifts_require_arithmetic_for_unbounded_type_parameters() {
    for (source, expected) in [
        ("fn f<T>(start: T, end: T) { let range = start..end; }", 0),
        (
            "fn f<T: std::ops::Add<i32, Output = T>>(start: T, end: T) { let range = start..end; }",
            1,
        ),
        ("fn f<T: foreign::Bound>(start: T, end: T) { let range = start..end; }", 1),
        ("fn f(start: u32, end: u32) { let range = start..end; }", 1),
    ] {
        let file = SourceFile::parse("subject.rs", source.into()).unwrap();
        assert_eq!(
            collect(&file, &Selection::parse("range.exclusive_to_inclusive").unwrap()).len(),
            expected,
            "{source}"
        );
    }
}

#[test]
fn numeric_method_names_do_not_override_known_operator_contracts() {
    for (source, expected) in [
        (
            "struct Counter; impl Counter { fn len(&self) -> bool { true } }
          fn f(counter: Counter) { consume(counter.len()); }",
            Vec::new(),
        ),
        (
            "struct Counter(i32);
          impl std::ops::Add<i32> for Counter {
              type Output = Self;
              fn add(self, value: i32) -> Self { Counter(self.0 + value) }
          }
          impl Counter { fn len(&self) -> Counter { Counter(self.0) } }
          fn f(counter: Counter) { consume(counter.len()); }",
            vec!["expr.increment"],
        ),
    ] {
        let file = SourceFile::parse("subject.rs", source.into()).unwrap();
        let cfg = CfgSet::unconditional();
        let defaults = Defaults::of_in(file.ast(), &cfg);
        let found = collect_with(&file, &Selection::parse("expr.increment,expr.decrement").unwrap(), &cfg, &defaults);
        assert_eq!(
            found
                .iter()
                .filter(|candidate| file.slice(&candidate.span) == "counter.len()")
                .map(|candidate| candidate.mutator)
                .collect::<Vec<_>>(),
            expected,
            "{source}"
        );
    }
}

#[test]
fn equivalent_defaults_are_omitted_after_scoped_local_macro_uses() {
    let file = SourceFile::parse(
        "subject.rs",
        r"fn parse(valid: bool) -> Option<()> {
            macro_rules! require {
                ($value:expr) => { if !$value { return None; } };
            }
            require!(valid);
            if valid { return None; }
            return Some(());
        }"
        .into(),
    )
    .unwrap();
    let candidates = collect(&file, &Selection::parse("return_value.default").unwrap());
    assert_eq!(
        candidates.iter().map(|candidate| file.slice(&candidate.span)).collect::<Vec<_>>(),
        ["Some(())"]
    );
}

#[test]
fn equivalent_unit_results_do_not_depend_on_caller_default_or_glob_imports() {
    let file = SourceFile::parse(
        "subject.rs",
        r"mod support { pub struct Token; }
        use support::*;
        struct Default;
        impl Default { fn default() -> bool { true } }
        fn advance(cursor: &mut usize) { *cursor += 1; }
        fn parse(cursor: &mut usize) { advance(cursor); }"
            .into(),
    )
    .unwrap();
    let candidates = collect(&file, &Selection::parse("call_result.default,stmt.delete_call").unwrap());
    assert!(
        candidates.iter().all(|candidate| candidate.mutator != "call_result.default"),
        "{candidates:?}"
    );
    assert!(candidates.iter().any(|candidate| candidate.mutator == "stmt.delete_call"));
}

#[test]
fn equivalent_unit_results_are_omitted_after_standard_value_macros() {
    let file = SourceFile::parse(
        "subject.rs",
        "fn advance(cursor: &mut usize) { *cursor += 1; }
         fn parse(cursor: &mut usize) { debug_assert!(*cursor < 10); advance(cursor); }"
            .into(),
    )
    .unwrap();
    assert!(collect(&file, &Selection::parse("call_result.default").unwrap()).is_empty());
}

#[test]
fn equivalent_default_proofs_do_not_cross_unknown_macro_expansions() {
    for source in [
        r"macro_rules! inject {
            () => { struct Default; impl Default { fn default() -> bool { true } } };
        }
        fn parse() -> bool { inject!(); return false; }",
        r"macro_rules! require {
            ($value:expr) => { if !$value { return false; } };
            () => { struct Default; impl Default { fn default() -> bool { true } } };
        }
        fn parse() -> bool { require!(); return false; }",
        r"macro_rules! require {
            ($value:expr) => { if !$value { return false; } };
        }
        fn parse() -> bool {
            macro_rules! require {
                () => { struct Default; impl Default { fn default() -> bool { true } } };
            }
            require!();
            return false;
        }",
        r"macro_rules! require {
            ($($value:tt)*) => { $($value)* };
        }
        fn parse() -> bool {
            require!(struct Default; impl Default { fn default() -> bool { true } });
            return false;
        }",
        r"fn parse() -> bool { require!(true); return false; }
        macro_rules! require {
            ($value:expr) => { if !$value { return false; } };
        }",
        r#"#[cfg(feature = "custom")]
        macro_rules! require {
            ($value:expr) => { if !$value { return false; } };
        }
        fn parse() -> bool { require!(true); return false; }"#,
    ] {
        let file = SourceFile::parse("subject.rs", source.into()).unwrap();
        let candidates = collect(&file, &Selection::parse("return_value.default").unwrap());
        assert!(
            candidates.iter().any(|candidate| file.slice(&candidate.span) == "false"),
            "{source}: {candidates:?}"
        );
    }
}

#[test]
fn equivalent_unit_proofs_keep_nonunit_and_shadowed_call_results() {
    for source in [
        "fn value() -> bool { true } fn parse() { let result = value(); }",
        "fn value() {} fn parse() { fn value() -> bool { true } let result = value(); }",
        "fn value() {} mod support { pub fn value() -> bool { true } }
         fn parse() { use support::value; let result = value(); }",
        "fn panicking() {} fn parse() { use std::thread::*; let result = panicking(); }",
        "#[transform] fn value() {} fn parse() { value(); }",
    ] {
        let file = SourceFile::parse("subject.rs", source.into()).unwrap();
        let candidates = collect(&file, &Selection::parse("call_result.default").unwrap());
        assert!(
            candidates
                .iter()
                .any(|candidate| matches!(file.slice(&candidate.span), "value()" | "panicking()")),
            "{source}: {candidates:?}"
        );
    }
}

#[test]
fn test_only_macro_redefinitions_invalidate_unit_call_proofs_only_when_possibly_active() {
    let selection = Selection::parse("call_result.default").unwrap();
    for (gate, expected) in [
        ("", [true, true, true, true]),
        ("#[cfg(test)]", [true, false, true, false]),
        ("#[cfg_attr(all(), cfg(test))]", [true, false, true, false]),
        ("#[cfg(all(test, feature = \"absent\"))]", [false; 4]),
        ("#[cfg(any())]", [false; 4]),
        ("#[cfg(test)] #[cfg(any())]", [false; 4]),
        ("#[allow(unused_macros)] #[cfg(any())]", [false; 4]),
        ("#[cfg(test)] #[cfg(not(test))]", [false; 4]),
        ("#[cfg(all(test, not(test)))]", [false; 4]),
        ("#[cfg(test)] #[cfg(any(not(test), feature = \"absent\"))]", [false; 4]),
        ("#[cfg(all(test, any(not(test), feature = \"absent\")))]", [false; 4]),
        ("#[cfg(test)] #[cfg_attr(test, cfg(unix))]", [true, false, false, false]),
        ("#[cfg(test)] #[cfg_attr(not(test), cfg(any()))]", [true, false, true, false]),
        (
            "#[cfg(test)] #[cfg_attr(version(\"99.0\"), cfg(any()))]",
            [true, false, true, false],
        ),
        (
            "#[cfg(test)] #[cfg_attr(test, cfg_attr(windows, cfg(any())))]",
            [true, false, false, false],
        ),
    ] {
        let declarations = format!(
            "macro_rules! shadow {{ () => {{{{}}}}; }}
             {gate}
             macro_rules! shadow {{ () => {{ fn value() -> u8 {{ 1 }} }}; }}"
        );
        for (scope, source) in [
            (
                "statement",
                format!("fn value() {{}} fn parse() {{ {declarations} shadow!(); let result = value(); }}"),
            ),
            (
                "module",
                format!("fn value() {{}} {declarations} fn parse() {{ shadow!(); let result = value(); }}"),
            ),
        ] {
            let file = SourceFile::parse("subject.rs", source).unwrap();
            for ((configuration, cfg), expected) in [
                ("unix test", CfgSet::parse("unix").with_test()),
                ("unix library", CfgSet::parse("unix")),
                ("windows test", CfgSet::parse("windows").with_test()),
                ("windows library", CfgSet::parse("windows")),
            ]
            .into_iter()
            .zip(expected)
            {
                let defaults = Defaults::of_source_in(file.ast(), &cfg, "subject.rs");
                for (collector, candidates) in [
                    ("standalone", collect_with(&file, &selection, &cfg, &defaults)),
                    (
                        "combined",
                        check_stated_and_collect_with(&file, &selection, &cfg, &defaults).unwrap(),
                    ),
                ] {
                    assert_eq!(
                        candidates.iter().map(|candidate| file.slice(&candidate.span)).collect::<Vec<_>>(),
                        if expected { vec!["value()"] } else { vec![] },
                        "gate={gate}, scope={scope}, cfg={configuration}, collector={collector}, expected={expected}"
                    );
                }
            }
        }
    }
}

#[test]
fn conditional_noop_macro_redefinitions_cannot_establish_unit_call_proofs() {
    let declarations = "macro_rules! shadow { () => { fn value() -> u8 { 1 } }; }
                        #[cfg(test)]
                        macro_rules! shadow { () => {{}}; }";
    let cfg = CfgSet::parse("").with_test();
    let selection = Selection::parse("call_result.default").unwrap();
    for (scope, source) in [
        (
            "statement",
            format!("fn value() {{}} fn parse() {{ {declarations} shadow!(); let result = value(); }}"),
        ),
        (
            "module",
            format!("fn value() {{}} {declarations} fn parse() {{ shadow!(); let result = value(); }}"),
        ),
    ] {
        let file = SourceFile::parse("subject.rs", source).unwrap();
        let defaults = Defaults::of_source_in(file.ast(), &cfg, "subject.rs");
        for (collector, candidates) in [
            ("standalone", collect_with(&file, &selection, &cfg, &defaults)),
            (
                "combined",
                check_stated_and_collect_with(&file, &selection, &cfg, &defaults).unwrap(),
            ),
        ] {
            assert_eq!(
                candidates.iter().map(|candidate| file.slice(&candidate.span)).collect::<Vec<_>>(),
                ["value()"],
                "scope={scope}, cfg=test, collector={collector}"
            );
        }
    }
}

#[test]
fn owned_string_values_do_not_require_a_trait_import_or_an_unqualified_type() {
    let file = SourceFile::parse(
        "subject.rs",
        r"#![no_std]
        extern crate alloc;
        fn text() -> alloc::string::String { panic!() }
        fn nested() -> Option<alloc::string::String> { panic!() }"
            .into(),
    )
    .unwrap();
    let candidates = collect(&file, &Selection::parse("fn_value.xyzzy_string,fn_value.some").unwrap());
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| (candidate.item_path.as_ref(), candidate.replacement.as_str()))
            .collect::<Vec<_>>(),
        [
            ("text", "alloc::string::String::from(\"xyzzy\")"),
            ("nested", "Some(alloc::string::String::new())"),
            ("nested", "Some(alloc::string::String::from(\"xyzzy\"))"),
        ]
    );
}

#[test]
fn typed_boolean_closures_keep_their_required_body_block() {
    let file = SourceFile::parse(
        "subject.rs",
        "fn f() { let literal = |value: &str| -> bool { !value.contains('{') }; }".into(),
    )
    .unwrap();
    let candidates = collect(&file, &Selection::parse("bool_expr.negate").unwrap());
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].shape, Shape::Block);
    let definitions = into_definitions(&file, candidates);
    let definition = &definitions[0];
    let rendered = instrument(
        file.text(),
        &[AssignedMutant::from_parts(
            Ordinal::new(1),
            definition.span(),
            &definition.replacement,
            definition.shape,
        )],
    )
    .unwrap();
    syn::parse_file(&rendered).unwrap();
    assert_eq!(
        rendered,
        "fn f() { let literal = |value: &str| -> bool { if ::gamma_rt::a(1u32) { !({ !value.contains('{') }) } else { { !value.contains('{') } } }; }"
    );
}

#[test]
fn boolean_replacements_preserve_borrowed_field_types() {
    let file = SourceFile::parse(
        "subject.rs",
        "struct Input<'a> { active: &'a mut bool, ended: &'a bool, ready: bool }
         fn f(active: &mut bool, ended: &bool, ready: bool) {
             let input = Input { active: &mut *active, ended: &*ended, ready: ready };
         }"
        .into(),
    )
    .unwrap();
    let candidates = collect(&file, &Selection::parse("bool_expr.negate").unwrap());
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| (file.slice(&candidate.span), candidate.replacement.as_str()))
            .collect::<Vec<_>>(),
        [("ready", "!(ready)")]
    );
}

#[test]
fn enum_valued_static_arrays_retain_promotion_without_hiding_runtime_calls() {
    let file = SourceFile::parse(
        "subject.rs",
        r#"extern crate self as current;
        pub enum Arity { Between(u8, u8), #[cfg(any())] build(u8, u8) }
        use Arity::Between;
        use Arity::Between as Bounds;
        mod api { pub use super::Arity::Between as Bounds; }
        use api::Bounds as Reexported;
        fn declarations() -> &'static [(&'static str, Arity)] {
            &[("padding", Arity::Between(1, 2))]
        }
        fn imported() -> &'static [Arity] { &[Between(1, 2)] }
        fn renamed() -> &'static [Arity] { &[Bounds(1, 2)] }
        fn reexported() -> &'static [Arity] { &[Reexported(1, 2), api::Bounds(3, 4)] }
        fn absolute<current: Factory>() -> &'static [Arity] { &[::current::Arity::Between(1, 2)] }
        fn runtime(value: u8) { consume(&[("padding", build(value, 2))]); }
        impl Arity {
            fn build(a: u8, b: u8) -> Self { Self::Between(a, b) }
            fn declarations() -> &'static [Self] { &[Self::Between(1, 2)] }
            fn shadowed_self<Arity: Factory>() -> &'static [Self] { &[Self::Between(1, 2)] }
            fn runtime() { consume(&[("padding", Self::build(1, 2))]); }
        }
        fn associated() { consume(&[("padding", Arity::build(1, 2))]); }
        fn computed() { consume(&[("padding", (|| 1u8)())]); }
        fn shadowed(Bounds: fn(u8, u8) -> Arity) { consume(&[("padding", Bounds(1, 2))]); }
        fn shadowed_item() {
            fn Between(a: u8, b: u8) -> Arity { Arity::Between(a, b) }
            consume(&[("padding", Between(1, 2))]);
        }
        trait Factory: Sized {
            fn Between(a: u8, b: u8) -> Self;
            fn runtime() { consume(&[("padding", Self::Between(1, 2))]); }
        }
        fn generic<Arity: Factory>() { consume(&[("padding", Arity::Between(1, 2))]); }
        fn defaulted<Arity: Factory + Default>() { consume(&[("padding", Arity::Between(1, 2))]); }
        trait Run { fn generic_self(); }
        impl<Arity: Factory> Run for Arity {
            fn generic_self() {
                consume(&[("padding", Self::Between(1, 2))]);
                impl crate::Arity {
                    fn nested<Arity: Factory>() -> &'static [Self] { &[Self::Between(3, 4)] }
                }
                consume(&[("padding", Self::Between(5, 6))]);
            }
        }
        trait RunDefault { fn defaulted_self(); }
        impl<Arity: Factory + Default> RunDefault for Arity {
            fn defaulted_self() { consume(&[("padding", Self::Between(1, 2))]); }
        }"#
        .into(),
    )
    .unwrap();
    let candidates = collect(
        &file,
        &Selection::parse("literal.int_to_zero,literal.str_to_empty,collection.reverse_array").unwrap(),
    );
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| (candidate.item_path.as_ref(), file.slice(&candidate.span)))
            .collect::<Vec<_>>(),
        [
            ("runtime", "\"padding\""),
            ("runtime", "2"),
            ("Arity::runtime", "\"padding\""),
            ("Arity::runtime", "1"),
            ("Arity::runtime", "2"),
            ("associated", "\"padding\""),
            ("associated", "1"),
            ("associated", "2"),
            ("computed", "\"padding\""),
            ("computed", "1u8"),
            ("shadowed", "\"padding\""),
            ("shadowed", "1"),
            ("shadowed", "2"),
            ("shadowed_item", "\"padding\""),
            ("shadowed_item", "1"),
            ("shadowed_item", "2"),
            ("Factory::runtime", "\"padding\""),
            ("Factory::runtime", "1"),
            ("Factory::runtime", "2"),
            ("generic", "\"padding\""),
            ("generic", "1"),
            ("generic", "2"),
            ("defaulted", "\"padding\""),
            ("defaulted", "1"),
            ("defaulted", "2"),
            ("<Arity as Run>::generic_self", "\"padding\""),
            ("<Arity as Run>::generic_self", "1"),
            ("<Arity as Run>::generic_self", "2"),
            ("<Arity as Run>::generic_self", "\"padding\""),
            ("<Arity as Run>::generic_self", "5"),
            ("<Arity as Run>::generic_self", "6"),
            ("<Arity as RunDefault>::defaulted_self", "\"padding\""),
            ("<Arity as RunDefault>::defaulted_self", "1"),
            ("<Arity as RunDefault>::defaulted_self", "2"),
        ]
    );
}

#[test]
fn inner_variant_imports_shadow_bindings_without_hiding_runtime_calls() {
    let file = SourceFile::parse(
        "subject.rs",
        r"enum E { V(u8) }
        fn parameter(V: fn(u8) -> E) -> &'static [E] {
            { use E::V; &[V(1)] }
        }
        fn inferred() -> &'static [E] {
            let V = E::V;
            { use E::V; &[V(2)] }
        }
        fn closure() {
            let f = |V| -> &'static [E] { use E::V; &[V(3)] };
            f(E::V as fn(u8) -> E);
        }
        fn local_binding() {
            use E::V;
            let V = |x| E::V(x);
            consume(&[V(4)]);
        }
        fn inner_binding() {
            use E::V;
            { let V = |x| E::V(x); consume(&[V(5)]); }
        }
        fn restored(V: fn(u8) -> E) {
            { use E::V; consume(&[V(6)]); }
            consume(&[V(7)]);
        }"
        .into(),
    )
    .unwrap();
    let candidates = collect(&file, &Selection::parse("literal.int_to_zero").unwrap());
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| (candidate.item_path.as_ref(), file.slice(&candidate.span)))
            .collect::<Vec<_>>(),
        [("local_binding", "4"), ("inner_binding", "5"), ("restored", "7")]
    );
}

#[test]
fn generic_constructor_names_respect_value_and_type_namespaces() {
    let file = SourceFile::parse(
        "subject.rs",
        r"enum E { V(u8) }
        use E::V;
        use E as Imported;
        fn bare<V>() -> &'static [E] { &[V(1)] }
        fn bare_defaulted<V: Default>() -> &'static [E] { &[V(2)] }
        fn imported<E>() -> &'static [crate::E] {
            use crate::E;
            &[E::V(3)]
        }
        fn renamed<Imported>() -> &'static [E] {
            { use crate::E as Imported; &[Imported::V(4)] }
        }
        fn repeated<Imported>() -> &'static [E] {
            use crate::E as Imported;
            { { &[Imported::V(5)] } }
        }
        fn grouped<E>() -> &'static [crate::E] {
            use crate::E::{self};
            &[E::V(8)]
        }
        fn grouped_renamed<Imported>() -> &'static [E] {
            use crate::E::{self as Imported};
            &[Imported::V(10)]
        }
        struct Runtime;
        impl Runtime { fn V(_: u8) -> Self { Self } }
        fn alias<E>() {
            use crate::E;
            { type E = Runtime; consume(&[E::V(9)]); }
        }
        fn outer<E>() {
            use crate::E;
            fn inner() -> &'static [E] { &[E::V(11)] }
        }
        fn outer_defaulted<E: Default>() {
            use crate::E;
            fn inner() -> &'static [E] { &[E::V(12)] }
        }
        trait Factory { fn V(x: u8) -> Self; }
        fn redeclared<E>() {
            use crate::E;
            fn inner<E: Factory>() { consume(&[E::V(13)]); }
        }
        fn generic<Imported: Factory>() { consume(&[Imported::V(6)]); }
        fn defaulted<Imported: Factory + Default>() { consume(&[Imported::V(7)]); }
        trait Run { fn run(); }
        impl<E: Factory> Run for E {
            fn run() { consume(&[E::V(15)]); }
        }
        fn after() -> &'static [E] { &[E::V(14)] }"
            .into(),
    )
    .unwrap();
    let candidates = collect(&file, &Selection::parse("literal.int_to_zero").unwrap());
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| (candidate.item_path.as_ref(), file.slice(&candidate.span)))
            .collect::<Vec<_>>(),
        [
            ("alias", "9"),
            ("redeclared::inner", "13"),
            ("generic", "6"),
            ("defaulted", "7"),
            ("<E as Run>::run", "15"),
        ]
    );
}

#[test]
fn trait_parameters_shadow_primitive_returns_without_leaking_to_later_functions() {
    let file = SourceFile::parse(
        "subject.rs",
        "trait Factory<bool> {
            fn value(input: bool) -> bool { input }
        }
        fn after(input: bool) -> bool { input }"
            .into(),
    )
    .unwrap();
    let candidates = collect(&file, &Selection::parse("fn_value.bool_true").unwrap());
    assert_eq!(
        candidates.iter().map(|candidate| candidate.item_path.as_ref()).collect::<Vec<_>>(),
        ["after"]
    );
}

#[test]
fn absolute_self_crate_constructors_resolve_enums_from_other_sources() {
    let file = SourceFile::parse(
        "lib.rs",
        r"extern crate self as current;
        use ::current::arity::Arity as Bounds;
        mod arity;
        mod core { pub mod option { pub enum Option { Some(u8) } } }
        fn absolute<current>() -> &'static [arity::Arity] {
            &[::current::arity::Arity::Between(1, 2)]
        }
        fn imported() -> &'static [Bounds] { &[Bounds::Between(3, 4)] }
        fn external() { consume(&[::core::option::Option::Some(9)]); }"
            .into(),
    )
    .unwrap();
    let cfg = CfgSet::unconditional();
    let mut defaults = Defaults::of_source_in(file.ast(), &cfg, "lib.rs");
    defaults.absorb(Defaults::of_source_in(
        &syn::parse_file("pub enum Arity { Between(u8, u8) }").unwrap(),
        &cfg,
        "arity.rs",
    ));
    defaults.bind_sources(&[
        ("lib.rs".into(), "lib.rs".into(), vec![]),
        ("arity.rs".into(), "lib.rs".into(), vec!["arity".into()]),
    ]);
    let candidates = collect_with(&file, &Selection::parse("literal.int_to_zero").unwrap(), &cfg, &defaults);
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| (candidate.item_path.as_ref(), file.slice(&candidate.span)))
            .collect::<Vec<_>>(),
        [("external", "9")]
    );
}

#[test]
fn imported_external_constructors_do_not_borrow_local_enum_identity() {
    let file = SourceFile::parse(
        "lib.rs",
        r"use ::std::sync::Arc as Shared;
        use Shared as SharedAgain;
        use ::current::model::E as Absolute;
        use crate::model::E as Rooted;
        use self::model::E as Relative;
        use model::E as Local;
        extern crate self as current;
        extern crate core as foreign;
        mod std { pub mod sync { pub enum Arc { new(u8) } } }
        mod core { pub mod option { pub enum Option { Some(u8) } } }
        mod model { pub enum E { V(u8) } }
        enum Entry { new(u8) }
        fn external_import() { consume(&[Shared::new(9)]); }
        fn external_chain() { consume(&[SharedAgain::new(10)]); }
        fn external_alias() { consume(&[foreign::option::Option::Some(11)]); }
        fn nested_import() {
            use ::std::sync::Arc as Nested;
            consume(&[Nested::new(12)]);
        }
        fn absolute() -> &'static [Absolute] { &[Absolute::V(1)] }
        fn rooted() -> &'static [Rooted] { &[Rooted::V(2)] }
        fn relative() -> &'static [Relative] { &[Relative::V(3)] }
        fn inherited() -> &'static [Local] { &[Local::V(4)] }
        fn rebound() -> &'static [Entry] {
            use Entry::new as Shared;
            &[Shared(6)]
        }
        mod child {
            use super::model::E;
            fn parent() -> &'static [E] { &[E::V(5)] }
            pub enum Shared { V(u8) }
            fn local() -> &'static [Shared] { &[Shared::V(7)] }
        }"
        .into(),
    )
    .unwrap();
    let cfg = CfgSet::unconditional();
    let mut defaults = Defaults::of_source_in(file.ast(), &cfg, "lib.rs");
    defaults.bind_sources(&[("lib.rs".into(), "lib.rs".into(), vec![])]);
    let candidates = collect_with(&file, &Selection::parse("literal.int_to_zero").unwrap(), &cfg, &defaults);
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| (candidate.item_path.as_ref(), file.slice(&candidate.span)))
            .collect::<Vec<_>>(),
        [
            ("external_import", "9"),
            ("external_chain", "10"),
            ("external_alias", "11"),
            ("nested_import", "12"),
        ]
    );
}

#[test]
fn borrowed_enum_arrays_resolve_variants_from_other_source_modules() {
    let file = SourceFile::parse(
        "client.rs",
        r#"use crate::arity::Arity as Bounds;
        use crate::arity::Arity::Between;
        use crate::arity::Arity::Between as Range;
        use crate::api::Range as Reexported;
        fn declarations(enabled: bool) -> &'static [(&'static str, Bounds)] {
            match enabled {
                true => &[("padding", Bounds::Between(1, 2))],
                false => &[],
            }
        }
        fn imported() -> &'static [Bounds] { &[Between(1, 2)] }
        fn renamed() -> &'static [Bounds] { &[Range(1, 2)] }
        fn reexported() -> &'static [Bounds] { &[Reexported(1, 2), crate::api::Range(3, 4)] }
        impl Bounds {
            fn declarations() -> &'static [Self] { &[Self::Between(1, 2)] }
            fn shadowed_self<Bounds: Factory>() -> &'static [Self] { &[Self::Between(1, 2)] }
            fn associated() { consume(&[("padding", Self::build(1, 2))]); }
        }
        fn runtime() { consume(&[("padding", Bounds::build(1, 2))]); }
        fn shadowed(Between: fn(u8, u8) -> Bounds) { consume(&[("padding", Between(1, 2))]); }
        trait Factory: Sized { fn Between(a: u8, b: u8) -> Self; }
        fn generic<Bounds: Factory>() { consume(&[("padding", Bounds::Between(1, 2))]); }
        fn defaulted<Bounds: Factory + Default>() { consume(&[("padding", Bounds::Between(1, 2))]); }
        trait Run { fn generic_self(); }
        impl<Bounds: Factory> Run for Bounds {
            fn generic_self() { consume(&[("padding", Self::Between(1, 2))]); }
        }
        trait RunDefault { fn defaulted_self(); }
        impl<Bounds: Factory + Default> RunDefault for Bounds {
            fn defaulted_self() { consume(&[("padding", Self::Between(1, 2))]); }
        }"#
        .into(),
    )
    .unwrap();
    let cfg = CfgSet::unconditional();
    let mut defaults = Defaults::of_source_in(file.ast(), &cfg, "client.rs");
    for (source, text) in [
        (
            "lib.rs",
            "mod arity; mod client; pub mod api { pub use crate::arity::Arity::Between as Range; }",
        ),
        (
            "arity.rs",
            "pub enum Arity { Between(u8, u8), #[cfg(any())] build(u8, u8) }
             impl Arity { pub fn build(a: u8, b: u8) -> Self { Self::Between(a, b) } }",
        ),
    ] {
        defaults.absorb(Defaults::of_source_in(&syn::parse_file(text).unwrap(), &cfg, source));
    }
    defaults.bind_sources(&[
        ("lib.rs".into(), "lib.rs".into(), vec![]),
        ("arity.rs".into(), "lib.rs".into(), vec!["arity".into()]),
        ("client.rs".into(), "lib.rs".into(), vec!["client".into()]),
    ]);
    let candidates = collect_with(
        &file,
        &Selection::parse("literal.int_to_zero,literal.str_to_empty,collection.reverse_array").unwrap(),
        &cfg,
        &defaults,
    );
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| (candidate.item_path.as_ref(), file.slice(&candidate.span)))
            .collect::<Vec<_>>(),
        [
            ("Bounds::associated", "\"padding\""),
            ("Bounds::associated", "1"),
            ("Bounds::associated", "2"),
            ("runtime", "\"padding\""),
            ("runtime", "1"),
            ("runtime", "2"),
            ("shadowed", "\"padding\""),
            ("shadowed", "1"),
            ("shadowed", "2"),
            ("generic", "\"padding\""),
            ("generic", "1"),
            ("generic", "2"),
            ("defaulted", "\"padding\""),
            ("defaulted", "1"),
            ("defaulted", "2"),
            ("<Bounds as Run>::generic_self", "\"padding\""),
            ("<Bounds as Run>::generic_self", "1"),
            ("<Bounds as Run>::generic_self", "2"),
            ("<Bounds as RunDefault>::defaulted_self", "\"padding\""),
            ("<Bounds as RunDefault>::defaulted_self", "1"),
            ("<Bounds as RunDefault>::defaulted_self", "2"),
        ]
    );
}

#[test]
fn self_constructors_resolve_in_the_impl_declaration_scope() {
    let declarations = "pub enum Arity { Between(u8, u8) }
        pub mod other { pub enum Arity { build(u8, u8) } }";
    let implementation = r#"impl Arity {
        fn build(a: u8, b: u8) -> Self { Self::Between(a, b) }
        fn shadowed_import() {
            use crate::other::Arity;
            consume(&[("padding", Self::build(1, 2))]);
        }
        fn shadowed_constructor() -> &'static [Self] {
            use crate::other::Arity;
            impl crate::other::Arity {
                fn nested() -> &'static [Self] { &[Self::build(3, 4)] }
            }
            &[Self::Between(1, 2)]
        }
    }"#;
    for cross_source in [false, true] {
        let (source, text) = if cross_source {
            ("client.rs", format!("use crate::Arity;\n{implementation}"))
        } else {
            ("lib.rs", format!("{declarations}\n{implementation}"))
        };
        let file = SourceFile::parse(source, text).unwrap();
        let cfg = CfgSet::unconditional();
        let mut defaults = Defaults::of_source_in(file.ast(), &cfg, source);
        if cross_source {
            defaults.absorb(Defaults::of_source_in(
                &syn::parse_file(&format!("{declarations}\nmod client;")).unwrap(),
                &cfg,
                "lib.rs",
            ));
            defaults.bind_sources(&[
                ("lib.rs".into(), "lib.rs".into(), vec![]),
                ("client.rs".into(), "lib.rs".into(), vec!["client".into()]),
            ]);
        }
        let candidates = collect_with(
            &file,
            &Selection::parse("literal.int_to_zero,literal.str_to_empty,collection.reverse_array").unwrap(),
            &cfg,
            &defaults,
        );
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| (candidate.item_path.as_ref(), file.slice(&candidate.span)))
                .collect::<Vec<_>>(),
            [
                ("Arity::shadowed_import", "\"padding\""),
                ("Arity::shadowed_import", "1"),
                ("Arity::shadowed_import", "2"),
            ],
            "cross_source={cross_source}"
        );
    }
}

#[test]
fn nested_traits_keep_self_and_type_parameters_in_their_own_scope() {
    let file = SourceFile::parse(
        "lib.rs",
        r#"mod subject {
            pub enum Arity { Between(u8, u8) }
            trait Constructor: Sized { fn Between(a: u8, b: u8) -> Self; }
            impl Arity {
                fn declarations() -> &'static [Self] {
                    trait Factory<Arity: Constructor>: Sized {
                        fn Between(a: u8, b: u8) -> Self;
                        fn runtime() {
                            consume(&[("padding", Self::Between(1, 2))]);
                            consume(&[("padding", Arity::Between(5, 6))]);
                        }
                    }
                    trait DefaultFactory<Arity: Constructor + Default> {
                        fn runtime() { consume(&[("padding", Arity::Between(7, 8))]); }
                    }
                    &[Self::Between(3, 4), Arity::Between(9, 10)]
                }
            }
        }"#
        .into(),
    )
    .unwrap();
    let candidates = collect(
        &file,
        &Selection::parse("literal.int_to_zero,literal.str_to_empty,collection.reverse_array").unwrap(),
    );
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| (candidate.item_path.as_ref(), file.slice(&candidate.span)))
            .collect::<Vec<_>>(),
        [
            ("subject::Arity::declarations::Factory::runtime", "\"padding\""),
            ("subject::Arity::declarations::Factory::runtime", "1"),
            ("subject::Arity::declarations::Factory::runtime", "2"),
            ("subject::Arity::declarations::Factory::runtime", "\"padding\""),
            ("subject::Arity::declarations::Factory::runtime", "5"),
            ("subject::Arity::declarations::Factory::runtime", "6"),
            ("subject::Arity::declarations::DefaultFactory::runtime", "\"padding\""),
            ("subject::Arity::declarations::DefaultFactory::runtime", "7"),
            ("subject::Arity::declarations::DefaultFactory::runtime", "8"),
        ]
    );
}

#[test]
fn qualified_impl_owners_are_not_shadowed_by_their_type_parameters() {
    for (owner, parameter) in [("::current::Arity", "current"), ("crate::Arity", "Arity")] {
        let file = SourceFile::parse(
            "lib.rs",
            format!(
                "extern crate self as current;
                pub enum Arity {{ Between(u8, u8) }}
                trait Factory<T>: Sized {{ fn declarations() -> &'static [Self]; }}
                impl<{parameter}> Factory<{parameter}> for {owner} {{
                    fn declarations() -> &'static [Self] {{ &[Self::Between(1, 2)] }}
                }}"
            ),
        )
        .unwrap();
        let candidates = collect(&file, &Selection::parse("literal.int_to_zero").unwrap());
        assert!(candidates.is_empty(), "{owner}: {candidates:?}");
    }
}

#[test]
fn nested_traits_restore_the_enclosing_impl_associated_types() {
    let file = SourceFile::parse(
        "lib.rs",
        "struct Owner;
        trait Outer { type Value; fn traverse(); fn value() -> Self::Value; }
        impl Outer for Owner {
            type Value = u8;
            fn traverse() { trait Nested { type Value; } }
            fn value() -> Self::Value { 7 }
        }"
        .into(),
    )
    .unwrap();
    let candidates = collect(&file, &Selection::parse("fn_value.zero").unwrap());
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| (candidate.item_path.as_ref(), candidate.replacement.as_str()))
            .collect::<Vec<_>>(),
        [("<Owner as Outer>::value", "0")]
    );
}

#[test]
fn shebang_spans_and_instrumentation_preserve_the_interpreter_line() {
    for prefix in ["#!/x\n", "#!/usr/bin/env -S cargo +nightly -Zscript\n", "#!/é\r\n"] {
        let file = SourceFile::parse("script.rs", format!("{prefix}fn f(v: u8) -> bool {{ 1 < 2 }}")).unwrap();
        let found = into_definitions(
            &file,
            collect(&file, &Selection::parse("relational.lt_to_le,parameter.default_shadow").unwrap()),
        );
        let comparison = found
            .iter()
            .find(|mutant| mutant.mutator.as_ref() == "relational.lt_to_le")
            .unwrap();
        assert_eq!(file.slice(comparison.span()), "1 < 2");
        assert_eq!(comparison.site.original, "1 < 2");
        assert_eq!(file.location(comparison.span().start).0, 2);
        let assigned = [AssignedMutant::from_parts(
            Ordinal::new(1),
            comparison.span(),
            &comparison.replacement,
            comparison.shape,
        )];
        let rendered = instrument(file.text(), &assigned).unwrap();
        assert!(rendered.starts_with(prefix), "{rendered}");
        syn::parse_file(&rendered).unwrap();
    }
    let file = SourceFile::parse(
        "script.rs",
        "#!/usr/bin/env -S cargo +nightly -Zscript\nfn f(v: u8) { g(v) }".into(),
    )
    .unwrap();
    assert!(!collect(&file, &Selection::parse("parameter.default_shadow").unwrap()).is_empty());
    for prefix in ["#![allow(unused)]", "#! [allow(unused)]", "#! /* not a shebang */ [allow(unused)]"] {
        let file = SourceFile::parse("attribute.rs", format!("{prefix}\nfn f() -> bool {{ 1 < 2 }}")).unwrap();
        assert!(file.ast().shebang.is_none(), "{prefix}");
        assert_eq!(file.ast().attrs.len(), 1);
        let found = collect(&file, &Selection::parse("relational.lt_to_le").unwrap());
        assert_eq!(file.slice(&found[0].span), "1 < 2");
    }
}

#[test]
#[cfg_attr(miri, ignore = "native parser and instrumentation check on a 2 MiB worker stack")]
fn ordinary_validation_conditions_fit_the_parser_and_instrumentation_budget() {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let check = |text| {
                let file = SourceFile::parse("validation.rs", text).unwrap();
                let found = into_definitions(&file, collect(&file, &Selection::parse("literal.bool_flip").unwrap()));
                assert_eq!(found.len(), 2);
                let assigned = [AssignedMutant::from_parts(
                    Ordinal::new(1),
                    found[0].span(),
                    &found[0].replacement,
                    found[0].shape,
                )];
                let rendered = instrument(file.text(), &assigned).unwrap();
                syn::parse_file(&rendered).unwrap();
            };
            for count in [32, 40] {
                let condition = std::iter::repeat_n("!sheet.values.is_empty()", count)
                    .collect::<Vec<_>>()
                    .join(" || ");
                check(format!(
                    "fn check(sheet: &Sheet) -> bool {{ if {condition} {{ return false; }} true }}"
                ));
            }
            for postfix in ["()", "[0]", ".call()"] {
                let text = (1..=NESTING_LIMIT * CHAIN_FACTOR + 1)
                    .map(|count| {
                        format!(
                            "fn check() -> bool {{ let _ = receiver{}; if ready {{ return false; }} true }}",
                            postfix.repeat(count)
                        )
                    })
                    .take_while(|text| !exceeds_nesting_limit(text))
                    .last()
                    .unwrap();
                check(text);
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
#[cfg_attr(
    miri,
    ignore = "native parser stress; small_operand_keyword_budget runs the same guard with a small test-util limit"
)]
fn operand_keywords_are_bounded_before_recursive_parsing() {
    for keyword in [
        "return ",
        "break ",
        "break 'out ",
        "break /* label */ 'out /* value */ ",
        "break 'r#out ",
        "yield ",
        "become ",
    ] {
        let deep = format!("fn f() {{ {}1 }}", keyword.repeat(1000));
        assert!(exceeds_nesting_limit(&deep), "{keyword}");
        let error = SourceFile::parse("deep.rs", deep).unwrap_err();
        assert!(error.is_skippable());
        assert!(!error.is_usage());
        assert_eq!(
            error.to_string(),
            format!(
                "deep.rs:1: nests deeper than {NESTING_LIMIT} levels of brackets, prefix operators, chained operators or postfix expressions"
            )
        );
        assert!(!exceeds_nesting_limit(&format!("fn f() {{ {}1 }}", keyword.repeat(8))));
    }

    assert!(!exceeds_nesting_limit(&"fn f() { return_value(); }".repeat(1000)));
}

#[test]
#[cfg_attr(
    miri,
    ignore = "native parser stress; small_bom_and_shebang_budget covers normalization under Miri"
)]
fn bom_and_shebang_are_normalized_before_both_nesting_checks() {
    let interpreter = format!("#!/{}{}", "(".repeat(1000), "return ".repeat(1000));
    for ending in ["\n", "\r\n", ""] {
        let body = if ending.is_empty() { "" } else { "fn f() {}" };
        let text = format!("\u{feff}{interpreter}{ending}{body}");
        assert!(!exceeds_nesting_limit(&text));
        let file = SourceFile::parse("script.rs", text).unwrap();
        assert_eq!(
            file.ast().shebang.as_deref(),
            Some(format!("{interpreter}{}", ending.trim_end_matches('\n')).as_str())
        );
    }

    let deep = format!("\u{feff}#!/x\nfn f() {{ {}1 }}", "return ".repeat(1000));
    assert!(exceeds_nesting_limit(&deep));
    let error = SourceFile::parse("deep.rs", deep).unwrap_err();
    assert!(error.is_skippable());
    assert!(!error.is_usage());
    assert_eq!(
        error.to_string(),
        format!(
            "deep.rs:2: nests deeper than {NESTING_LIMIT} levels of brackets, prefix operators, chained operators or postfix expressions"
        )
    );
}

#[cfg(feature = "test-util")]
#[test]
fn small_operand_keyword_budget() {
    use cargo_gamma_engine::parse::test_util;

    let keywords: &[&str] = if cfg!(miri) {
        &["break 'x "]
    } else {
        &[
            "return ",
            "break ",
            "break 'out ",
            "break /* label */ 'out /* value */ ",
            "break 'r#out ",
            "yield ",
            "become ",
        ]
    };
    for keyword in keywords {
        let boundary = format!("fn f() {{ {}1 }}", keyword.repeat(4));
        let overflow = format!("fn f() {{ {}1 }}", keyword.repeat(5));
        assert!(!test_util::exceeds_nesting_limit(&boundary, 2));
        assert!(test_util::exceeds_nesting_limit(&overflow, 2));
        let error = test_util::parse("deep.rs", overflow, 2).unwrap_err();
        assert!(error.is_skippable());
        assert!(!error.is_usage());
        assert_eq!(
            error.to_string(),
            "deep.rs:1: nests deeper than 2 levels of brackets, prefix operators, chained operators or postfix expressions"
        );
    }
    assert!(!test_util::exceeds_nesting_limit("return_value", 2));
}

#[cfg(feature = "test-util")]
#[test]
fn small_bom_and_shebang_budget() {
    use cargo_gamma_engine::parse::test_util;

    let endings: &[&str] = if cfg!(miri) { &["\r\n"] } else { &["\n", "\r\n", ""] };
    let interpreter = "#!/(((((((((!!!!!!!!!";
    for ending in endings {
        let text = format!("\u{feff}{interpreter}{ending}");
        assert!(!test_util::exceeds_nesting_limit(&text, 2));
        let file = test_util::parse("script.rs", text, 2).unwrap();
        assert!(file.has_bom());
        assert_eq!(file.text(), format!("{interpreter}{ending}"));
        assert_eq!(
            file.ast().shebang.as_deref(),
            Some(format!("{interpreter}{}", ending.trim_end_matches('\n')).as_str())
        );
        assert_eq!(file.ast().items.len(), 0);
    }
}
