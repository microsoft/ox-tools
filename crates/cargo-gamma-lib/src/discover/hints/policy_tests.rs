// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::io::Error as IoError;

use crate::cfg::CfgSet;
use crate::ops::Selection;
use crate::ops::collect::{Defaults, collect, collect_with, into_mutants};
use crate::parse::SourceFile;

#[cfg_attr(test, test)]
pub fn cleanup_preserves_cross_file_default_identities() {
    let unit = "#[derive(Default)] pub struct Widget;\n";
    let fields = "#[derive(Default)] pub struct Widget { pub value: u8 }\n";
    assert_cleanup_preserves_package_identities(&[
        (
            "mod model; pub fn widget() -> model::Widget { model::Widget }\n",
            "fn_value.default",
            "model",
            unit,
        ),
        (
            "mod std; pub fn widget() -> std::Widget { std::Widget }\n",
            "fn_value.default",
            "std",
            unit,
        ),
        (
            "mod model; pub fn set(value: &mut model::Widget) { *value = model::Widget; }\n",
            "assign_value.default",
            "model",
            unit,
        ),
        (
            "mod model; pub fn set() { let mut value = model::Widget { value: 1 }; value = model::Widget { value: 2 }; }\n",
            "assign_value.default",
            "model",
            fields,
        ),
        (
            "mod model; use crate::model::std::{self}; pub fn widget() -> std::Widget { std::Widget }\n",
            "fn_value.default",
            "model",
            "pub mod std { #[derive(Default)] pub struct Widget; }\n",
        ),
        (
            "mod model; use model::Choice; pub fn set() { let mut value = Choice::First; value = Choice::Second; }\n",
            "assign_value.default",
            "model",
            "#[derive(Default)] pub enum Choice { #[default] First, Second }\n",
        ),
        (
            "mod model; struct Widget(u8); pub fn set() { let mut value = Widget(1); value = Widget(2); }\n",
            "assign_value.default",
            "model",
            "impl Default for crate::Widget { fn default() -> Self { Self(0) } }\n",
        ),
        (
            "mod model; struct Widget; pub fn set() { let mut value = Widget; value = Widget; }\n",
            "assign_value.default",
            "model",
            "impl Default for crate::Widget { fn default() -> Self { Self } }\n",
        ),
        (
            "mod model; use crate::model::Widget; pub fn set() { let mut value: Widget = Widget; value = Widget; }\n",
            "assign_value.default",
            "model",
            unit,
        ),
        (
            "mod model; pub fn set() { let mut value: Other = Other; value = Other; } use crate::model::Widget as Other;\n",
            "assign_value.default",
            "model",
            unit,
        ),
    ]);
}

#[cfg_attr(test, test)]
pub fn cleanup_retains_bare_imported_values_until_the_use_disappears() {
    let hints = survivor_hints();
    for (import, name) in [("Widget", "Widget"), ("Widget as Other", "Other")] {
        let clean = |body: &str| {
            let text = format!("mod model; pub fn set() {{ {body} }} use crate::model::{import};");
            hints
                .cleaned_with(Utf8Path::new("workspace"), &[], |path, _, _| Ok(path.to_owned()), |_| Ok(Some(text.clone())))
                .unwrap()
                .0
        };
        assert_eq!(clean(&format!("let mut value = {name}; value = {name};")).mutants, hints.mutants);
        assert_eq!(clean("").mutants, [] as [Hint; 0]);
    }
}

#[cfg_attr(not(miri), cfg(test))]
fn assert_cleanup_preserves_package_identities(cases: &[(&str, &str, &str, &str)]) {
    let root = Utf8Path::new("workspace");
    let cfg = CfgSet::unconditional();
    let mut losses = Vec::new();
    for &(text, selected, module, model_text) in cases {
        let model_path = format!("src/{module}.rs");
        let model = SourceFile::parse(model_path.clone(), model_text.into()).expect("the test supplies a valid module fixture");
        let source = SourceFile::parse("src/lib.rs", text.into()).expect("the test supplies a valid source fixture");
        // Seed real campaign identities from package-wide evidence. File-local cleanup cannot
        // treat its narrower view of Default implementations as proof that those IDs are stale.
        let mut defaults = Defaults::of_source_in(source.ast(), &cfg, "src/lib.rs");
        defaults.absorb(Defaults::of_source_in(model.ast(), &cfg, &model_path));
        defaults.bind_sources(&[
            ("src/lib.rs".into(), "src/lib.rs".into(), Vec::new()),
            (model_path, "src/lib.rs".into(), vec![module.into()]),
        ]);
        let selection = Selection::parse(selected).expect("the test table uses supported selection names");
        let mutants = into_mutants(&source, "subject", collect_with(&source, &selection, &cfg, &defaults));
        assert_eq!(mutants.len(), 1, "{text}");
        let mut hints = survivor_hints();
        hints.mutants[0].id = mutants[0].id.clone();
        hints.mutants[0].killer = Some(killer("retained"));
        hints.generalized = record::GeneralizedHints::empty_supported();
        hints.generalized.test_sets = vec![vec![killer("retained")]];
        hints.generalized.reach = vec![record::ReachCluster {
            site: record::SiteIdentity::from_mutant(&mutants[0]),
            test_set: 0,
        }];
        let clean = |text: &str| {
            hints
                .cleaned_with(root, &[], |path, _, _| Ok(path.to_owned()), |_| Ok(Some(text.to_owned())))
                .expect("the fixture supplies readable source and supported hints")
                .0
        };
        let retained = clean(text);
        if retained.mutants != hints.mutants || retained.generalized != hints.generalized {
            losses.push(text);
        }
        let obsolete = clean("pub const VALUE: u8 = 7;\n");
        assert_eq!(obsolete.mutants, [] as [Hint; 0]);
        assert_eq!(obsolete.generalized, record::GeneralizedHints::empty_supported());
    }
    assert_eq!(losses, [] as [&str; 0], "live exact or reach hints were removed");
}

#[cfg_attr(test, test)]
pub fn cleanup_preserves_fallback_identities_when_stated_values_suppress_them() {
    assert_single_source_identities("#[gamma::value(9)] pub fn value(a: u8) -> u8 { a + 1 }\n", "fn_value.zero");
}

#[cfg_attr(test, test)]
pub fn cleanup_preserves_colliding_narrow_selection_exact_and_reach_identities() {
    assert_single_source_identities("pub fn value() -> i32 { 0 }\n", "literal.int_to_one");
}

#[cfg_attr(not(miri), cfg(test))]
fn assert_single_source_identities(text: &str, selected: &str) {
    let root = Utf8Path::new("workspace");
    let source = SourceFile::parse("src/lib.rs", text.into()).unwrap();
    let selection = Selection::parse(selected).unwrap();
    let mutants = into_mutants(&source, "subject", collect(&source, &selection));
    assert_eq!(mutants.len(), 1);
    let mut hints = survivor_hints();
    hints.mutants[0].id = mutants[0].id.clone();
    hints.generalized = record::GeneralizedHints::empty_supported();
    hints.generalized.test_sets = vec![vec![killer("retained")]];
    hints.generalized.reach = vec![record::ReachCluster {
        site: record::SiteIdentity::from_mutant(&mutants[0]),
        test_set: 0,
    }];
    let resolved = root.join("physical.rs");
    let (cleaned, _) = hints
        .cleaned_with(root, &[], |_, _, _| Ok(resolved.clone()), |path| {
            assert_eq!(path, resolved);
            Ok(Some(text.to_owned()))
        })
        .unwrap();
    assert_eq!(cleaned.mutants, hints.mutants);
    assert_eq!(cleaned.generalized, hints.generalized);
    let (obsolete, _) = hints
        .cleaned_with(root, &[], |path, _, _| Ok(path.to_owned()), |_| Ok(Some("pub const VALUE: u8 = 7;\n".into())))
        .unwrap();
    assert_eq!(obsolete.mutants, [] as [Hint; 0]);
    assert_eq!(obsolete.generalized, GeneralizedHints::empty_supported());
}

#[cfg_attr(test, test)]
pub fn cleanup_checks_non_path_call_arguments_and_keeps_plain_closures_cleanable() {
    let root = Utf8Path::new("workspace");
    for (expression, retain) in [
        ("(|| 0)()", false),
        ("(|_| 0)(model::Widget(1))", true),
        ("(|_| 0)(model::Choice::First)", true),
    ] {
        let text = format!("mod model; pub fn value() -> i32 {{ {expression} }}");
        let hints = survivor_hints();
        let (cleaned, _) = hints
            .cleaned_with(root, &[], |path, _, _| Ok(path.to_owned()), |_| Ok(Some(text.clone())))
            .unwrap();
        if retain {
            assert_eq!(cleaned.mutants, hints.mutants);
        } else {
            assert_eq!(cleaned.mutants, [] as [Hint; 0]);
        }
    }
}

#[cfg_attr(test, test)]
pub fn cleanup_still_removes_stale_hints_with_standard_value_paths_and_constructor_calls() {
    let root = Utf8Path::new("workspace");
    for namespace in ["std", "core"] {
        let text = format!(
            "pub fn value(input: i32) -> i32 {{ let _ = {namespace}::option::Option::Some(input); let _ = {namespace}::option::Option::<i32>::None; 0 }}"
        );
        let (cleaned, _) = survivor_hints()
            .cleaned_with(root, &[], |path, _, _| Ok(path.to_owned()), |_| Ok(Some(text.clone())))
            .unwrap();
        assert_eq!(cleaned.mutants, [] as [Hint; 0]);
    }
}

#[cfg_attr(test, test)]
pub fn cleanup_traverses_standard_struct_fields_for_inferred_type_uncertainty() {
    let root = Utf8Path::new("workspace");
    for namespace in ["std", "core"] {
        for (value, retain) in [("model::Widget { value: 1 }", true), ("1", false)] {
            let text =
                format!("mod model; pub fn value() -> i32 {{ let _ = {namespace}::ops::Range {{ start: {value}, end: {value} }}; 0 }}");
            let hints = survivor_hints();
            let (cleaned, _) = hints
                .cleaned_with(root, &[], |path, _, _| Ok(path.to_owned()), |_| Ok(Some(text.clone())))
                .unwrap();
            if retain {
                assert_eq!(cleaned.mutants, hints.mutants);
            } else {
                assert_eq!(cleaned.mutants, [] as [Hint; 0]);
            }
        }
    }
}

#[cfg_attr(test, test)]
pub fn cleanup_returns_scripted_source_failures_and_removes_missing_sources() {
    let root = Utf8Path::new("workspace");
    for (outcome, expected) in [
        (Ok(None), Some("`src/lib.rs` exceeds the source size limit while cleaning hints")),
        (Err(IoError::from(ErrorKind::NotFound)), None),
        (Err(IoError::from(ErrorKind::NotADirectory)), None),
        (
            Err(IoError::new(ErrorKind::PermissionDenied, "unreadable")),
            Some("could not read `src/lib.rs` while cleaning hints: unreadable"),
        ),
    ] {
        let hints = survivor_hints();
        let mut outcome = Some(outcome);
        let result = hints.cleaned_with(
            root,
            &[],
            |path, _, _| Ok(path.to_owned()),
            |path| {
                assert_eq!(path, root.join("src/lib.rs"));
                outcome.take().expect("the fixture references one source file")
            },
        );
        match expected {
            Some(expected) => {
                let failure = result.unwrap_err();
                assert!(!failure.is_usage());
                assert_eq!(failure.to_string(), expected);
            }
            None => assert_eq!(result.unwrap().0.mutants, [] as [Hint; 0]),
        }
        assert!(outcome.is_none());
        assert_eq!(hints.mutants.len(), 1);
    }
}

#[cfg_attr(test, test)]
pub fn cleanup_traverses_standard_path_type_arguments_for_package_default_uncertainty() {
    let hints = survivor_hints();
    let text = "pub fn value() -> i32 { let _ = core::option::Option::<model::Widget>::None; 0 }";
    let (cleaned, _) = hints
        .cleaned_with(
            Utf8Path::new("workspace"),
            &[],
            |path, _, _| Ok(path.to_owned()),
            |_| Ok(Some(text.into())),
        )
        .unwrap();
    assert_eq!(cleaned.mutants, hints.mutants);
}

#[cfg_attr(test, test)]
pub fn cleanup_preserves_configured_error_payload_identities() {
    let text = "pub fn value() -> core::result::Result<u8, u8> { core::result::Result::Ok(9) }";
    let source = SourceFile::parse("src/lib.rs", text.into()).unwrap();
    let mut selection = Selection::parse("fn_value.err_with").unwrap();
    let errors = vec!["7".into(), "8".into()];
    selection.set_errors(errors.clone());
    let mutants = into_mutants(&source, "subject", collect(&source, &selection));
    assert_eq!(mutants.len(), 2);
    let mut hints = survivor_hints();
    hints.mutants = mutants
        .iter()
        .map(|mutant| Hint {
            file: "src/lib.rs".into(),
            id: mutant.id.clone(),
            killer: Some(killer("retained")),
            unviable: false,
        })
        .collect();
    for (policies, retained) in [(vec![vec!["1".into()], errors], true), (vec![], false)] {
        let (cleaned, _) = hints
            .cleaned_with(
                Utf8Path::new("workspace"),
                &policies,
                |path, _, _| Ok(path.to_owned()),
                |_| Ok(Some(text.into())),
            )
            .unwrap();
        assert_eq!(cleaned.mutants.len(), if retained { 2 } else { 0 });
    }
}

#[cfg_attr(test, test)]
pub fn cleanup_retains_uncertain_return_types_and_shadowed_type_names_but_cleans_known_types() {
    let root = Utf8Path::new("cleanup-type-context");
    let clean = |text: &str| {
        SourceFile::parse("src/lib.rs", text.into()).unwrap();
        survivor_hints().cleaned_with(root, &[], |path, _, _| Ok(path.to_owned()), |_| Ok(Some(text.into()))).unwrap().0
    };
    // Keep one package type, one shadow and one cleanable import under the interpreter.
    let cases = [
        ("model::Widget", "mod model;", true),
        ("u8", "use model::Widget as u8;", true),
        ("u8", "use model::Widget as Other;", false),
        ("core::option::Option<model::Widget>", "", true),
        ("impl Iterator<Item = model::Widget>", "", true),
        ("impl core::iter::Iterator<Item = u8>", "", true),
        ("<model::Widget as Factory>::Value", "", true),
        ("<u8 as core::ops::Add>::Output", "", true),
        ("u8", "type u8 = model::Widget;", true),
        ("u8", "type u8 = u16;", true),
        ("Widget", "use model::Widget;", true),
        ("u8::Associated", "", true),
        ("u8", "struct std;", true),
        ("u8", "struct std { value: u8 }", true),
        ("u8", "struct std(u8);", true),
        ("u8", "enum core { Value }", true),
        ("u8", "union alloc { value: u8 }", true),
        ("u8", "trait std {}", true),
        ("u8", "extern crate model as std;", true),
        ("u8", "extern crate model;", false),
        ("u8", "use model::u8;", true),
        ("u8", "use model::Widget;", false),
        ("u8", "use model::*;", true),
        ("u8", "use core::primitive::u8 as Other;", false),
        ("u8", "use core::primitive::u8;", true),
        ("u8", "use core::primitive::u8 as u8;", true),
        ("u8", "#[cfg(test)] mod tests { use super::*; }", false),
        ("u8", "#[test] fn test_only() -> model::Widget { loop {} }", false),
        ("u8", "", false),
        ("u8", "struct Holder { value: u8 }", false),
        ("u8", "struct Holder(u8);", false),
        ("core::option::Option<u8>", "", false),
        ("()", "", false),
    ];
    let cases = if cfg!(miri) { &cases[..3] } else { &cases[..] };
    for &(output, declaration, retained) in cases {
        let text = format!("{declaration}\npub fn value() -> {output} {{ loop {{}} }}\n");
        assert_eq!(clean(&text).mutants.len(), usize::from(retained), "{text}");
    }
    if cfg!(miri) {
        return;
    }
    assert_eq!(clean("pub fn value() {}").mutants, [] as [Hint; 0]);
    for output in [
        "bool", "char", "&str", "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32",
        "i64", "i128", "isize", "f32", "f64", "std::vec::Vec<u8>", "alloc::vec::Vec<u8>",
    ] {
        assert!(clean(&format!("pub fn value() -> {output} {{ loop {{}} }}\n")).mutants.is_empty(), "{output}");
    }
}

#[cfg_attr(not(miri), cfg(test))]
fn killer(test: &str) -> Killer {
    Killer {
        package: "subject".to_owned(),
        target: "lib".to_owned(),
        test: test.to_owned(),
    }
}

#[cfg_attr(not(miri), cfg(test))]
fn hint_context() -> HintContext {
    HintContext {
        repo_sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        generated_on: "2026-09-16".to_owned(),
    }
}

#[cfg_attr(not(miri), cfg(test))]
pub(super) fn survivor_hints() -> Hints {
    Hints {
        version: VERSION,
        tool: format!("{TOOL_PREFIX}fixture"),
        context: hint_context(),
        mutants: vec![Hint {
            file: "src/lib.rs".into(),
            id: "deadbeefcafe".into(),
            killer: Some(killer("tests::caught")),
            unviable: false,
        }],
        generalized: GeneralizedHints::empty_supported(),
    }
}
