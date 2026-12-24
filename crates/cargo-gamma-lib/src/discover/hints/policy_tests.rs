// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#[cfg_attr(test, test)]
fn cleanup_preserves_cross_file_default_and_selection_dependent_return_identities() {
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
            "#[gamma::value(9)] pub fn value(a: u8) -> u8 { a + 1 }\n",
            "fn_value.zero",
            "model",
            unit,
        ),
    ]);
}

#[cfg_attr(not(miri), cfg(test))]
fn assert_cleanup_preserves_package_identities(cases: &[(&str, &str, &str, &str)]) {
    let root = Utf8Path::new("workspace");
    let cfg = crate::cfg::CfgSet::unconditional();
    let mut losses = Vec::new();
    for &(text, selected, module, model_text) in cases {
        let model_path = format!("src/{module}.rs");
        let model =
            crate::parse::SourceFile::parse(model_path.clone(), model_text.into()).expect("the test supplies a valid module fixture");
        let source = crate::parse::SourceFile::parse("src/lib.rs", text.into()).expect("the test supplies a valid source fixture");
        let mut defaults = crate::ops::collect::Defaults::of_source_in(source.ast(), &cfg, "src/lib.rs");
        defaults.absorb(crate::ops::collect::Defaults::of_source_in(model.ast(), &cfg, &model_path));
        defaults.bind_sources(&[
            ("src/lib.rs".into(), "src/lib.rs".into(), Vec::new()),
            (model_path, "src/lib.rs".into(), vec![module.into()]),
        ]);
        let selection = crate::ops::Selection::parse(selected).expect("the test table uses supported selection names");
        let mutants = crate::ops::collect::into_mutants(
            &source,
            "subject",
            crate::ops::collect::collect_with(&source, &selection, &cfg, &defaults),
        );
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
fn cleanup_preserves_colliding_narrow_selection_exact_and_reach_identities() {
    let root = Utf8Path::new("workspace");
    let text = "pub fn value() -> i32 { 0 }\n";
    let source = crate::parse::SourceFile::parse("src/lib.rs", text.into()).unwrap();
    let selection = crate::ops::Selection::parse("literal.int_to_one").unwrap();
    let mutants = crate::ops::collect::into_mutants(&source, "subject", crate::ops::collect::collect(&source, &selection));
    assert_eq!(mutants.len(), 1);
    let mut hints = survivor_hints();
    hints.mutants[0].id = mutants[0].id.clone();
    hints.generalized = record::GeneralizedHints::empty_supported();
    hints.generalized.test_sets = vec![vec![killer("retained")]];
    hints.generalized.reach = vec![record::ReachCluster {
        site: record::SiteIdentity::from_mutant(&mutants[0]),
        test_set: 0,
    }];
    let cleaned = hints
        .cleaned_with(root, &[], |path, _, _| Ok(path.to_owned()), |_| Ok(Some(text.to_owned())))
        .unwrap();
    assert_eq!(cleaned.mutants, hints.mutants);
    assert_eq!(cleaned.generalized, hints.generalized);
}

#[cfg_attr(test, test)]
fn cleanup_checks_non_path_call_arguments_and_keeps_plain_closures_cleanable() {
    let root = Utf8Path::new("workspace");
    for (expression, retain) in [
        ("(|| 0)()", false),
        ("(|_| 0)(model::Widget(1))", true),
        ("(|_| 0)(model::Choice::First)", true),
    ] {
        let text = format!("mod model; pub fn value() -> i32 {{ {expression} }}");
        let hints = survivor_hints();
        let cleaned = hints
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
fn cleanup_still_removes_stale_hints_with_standard_value_paths_and_constructor_calls() {
    let root = Utf8Path::new("workspace");
    for namespace in ["std", "core"] {
        let text = format!(
            "pub fn value(input: i32) -> i32 {{ let _ = {namespace}::option::Option::Some(input); let _ = {namespace}::option::Option::<i32>::None; 0 }}"
        );
        let cleaned = survivor_hints()
            .cleaned_with(root, &[], |path, _, _| Ok(path.to_owned()), |_| Ok(Some(text.clone())))
            .unwrap();
        assert_eq!(cleaned.mutants, [] as [Hint; 0]);
    }
}

#[cfg_attr(test, test)]
fn cleanup_traverses_standard_struct_fields_for_inferred_type_uncertainty() {
    let root = Utf8Path::new("workspace");
    for namespace in ["std", "core"] {
        for (value, retain) in [("model::Widget { value: 1 }", true), ("1", false)] {
            let text =
                format!("mod model; pub fn value() -> i32 {{ let _ = {namespace}::ops::Range {{ start: {value}, end: {value} }}; 0 }}");
            let hints = survivor_hints();
            let cleaned = hints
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
fn cleanup_returns_scripted_source_failures_and_removes_missing_sources() {
    let root = Utf8Path::new("workspace");
    for (outcome, expected) in [
        (Ok(None), Some("`src/lib.rs` exceeds the source size limit while cleaning hints")),
        (Err(std::io::Error::from(std::io::ErrorKind::NotFound)), None),
        (
            Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "unreadable")),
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
            None => assert_eq!(result.unwrap().mutants, [] as [Hint; 0]),
        }
        assert!(outcome.is_none());
        assert_eq!(hints.mutants.len(), 1);
    }
}

#[cfg_attr(test, test)]
fn cleanup_traverses_standard_path_type_arguments_for_package_default_uncertainty() {
    let hints = survivor_hints();
    let text = "pub fn value() -> i32 { let _ = core::option::Option::<model::Widget>::None; 0 }";
    let cleaned = hints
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
fn cleanup_preserves_configured_error_payload_identities() {
    let text = "pub fn value() -> core::result::Result<u8, u8> { core::result::Result::Ok(9) }";
    let source = crate::parse::SourceFile::parse("src/lib.rs", text.into()).unwrap();
    let mut selection = crate::ops::Selection::parse("fn_value.err_with").unwrap();
    let errors = vec!["7".into(), "8".into()];
    selection.set_errors(errors.clone());
    let mutants = crate::ops::collect::into_mutants(&source, "subject", crate::ops::collect::collect(&source, &selection));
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
    for (errors, retained) in [(errors.as_slice(), true), (&[][..], false)] {
        let cleaned = hints
            .cleaned_with(
                Utf8Path::new("workspace"),
                errors,
                |path, _, _| Ok(path.to_owned()),
                |_| Ok(Some(text.into())),
            )
            .unwrap();
        assert_eq!(cleaned.mutants.len(), if retained { 2 } else { 0 });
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
fn survivor_hints() -> Hints {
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
