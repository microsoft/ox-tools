// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

use cargo_gamma_engine::cfg::CfgSet;
use cargo_gamma_engine::ops::collect::{Defaults, Shape, collect, collect_with, into_definitions};
use cargo_gamma_engine::ops::registry::Selection;
use cargo_gamma_engine::parse::nesting::NESTING_LIMIT;
use cargo_gamma_engine::parse::{SourceFile, exceeds_nesting_limit};
use cargo_gamma_engine::schema::{AssignedMutant, Ordinal, instrument};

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
#[cfg_attr(
    miri,
    ignore = "native namespace matrix; small source and borrowed-field cases retain interpreter coverage"
)]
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
#[cfg_attr(
    miri,
    ignore = "native import-shadowing matrix; small borrowed-field and closure cases retain interpreter coverage"
)]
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
#[cfg_attr(
    miri,
    ignore = "native namespace matrix; small source and borrowed-field cases retain interpreter coverage"
)]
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
#[cfg_attr(
    miri,
    ignore = "native cross-source namespace fixture; small source and borrowed-field cases retain interpreter coverage"
)]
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
#[cfg_attr(
    miri,
    ignore = "native import-resolution matrix; absolute_self_crate_constructors retains a small cross-source case"
)]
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
#[cfg_attr(
    miri,
    ignore = "native cross-source matrix; absolute_self_crate_constructors retains a small cross-source case"
)]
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
#[cfg_attr(
    miri,
    ignore = "native same-source/cross-source constructor matrix; small source and borrowed-field cases retain interpreter coverage"
)]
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
#[cfg_attr(
    miri,
    ignore = "native nested-namespace matrix; small associated-type and borrowed-field cases retain interpreter coverage"
)]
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
#[cfg_attr(
    miri,
    ignore = "native qualified-owner matrix; small associated-type and borrowed-field cases retain interpreter coverage"
)]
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
#[cfg_attr(
    miri,
    ignore = "native shebang instrumentation matrix reparses generated Rust; small BOM/shebang and closure instrumentation cases remain interpreted"
)]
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
