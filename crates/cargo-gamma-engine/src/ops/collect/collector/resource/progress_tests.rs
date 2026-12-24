// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::cfg::CfgSet;
use crate::ops::collect::{Candidate, collect_in};
use crate::ops::registry::Selection;
use crate::parse::SourceFile;

fn candidates(source: &str, selector: &str) -> Vec<Candidate> {
    let file = SourceFile::parse("progress.rs", source.into()).unwrap();
    collect_in(&file, &Selection::parse(selector).unwrap(), &CfgSet::unconditional())
}

#[test]
fn byte_cursor_progress_keeps_forward_and_backward_alternatives() {
    let source =
        "fn scan(text:&str, mut i:usize) { let bytes=text.as_bytes(); while i<bytes.len() && bytes[i].is_ascii_whitespace() { i+=1; } }";
    let found = candidates(
        source,
        "stmt.delete_assign,literal.int_decrement,literal.int_increment,assign.add_to_sub",
    );
    assert!(!found.iter().any(|candidate| candidate.mutator == "stmt.delete_assign"));
    assert!(!found.iter().any(|candidate| candidate.mutator == "literal.int_decrement"));
    assert!(
        found
            .iter()
            .any(|candidate| candidate.mutator == "literal.int_increment" && candidate.replacement == "2")
    );
    assert!(found.iter().any(|candidate| candidate.mutator == "assign.add_to_sub"));
}

#[test]
fn byte_cursor_proofs_retain_unknown_effects_and_extension_traits() {
    for source in [
        "fn scan(text:&str,mut i:usize,mut callback:impl FnMut()){let bytes=text.as_bytes();while i<bytes.len(){callback();i+=1;}}",
        "use external::Methods;fn scan(text:&str,mut i:usize){let bytes=text.as_bytes();while i<bytes.len(){i+=1;}}",
    ] {
        let found = candidates(source, "stmt.delete_assign");
        assert!(found.iter().any(|candidate| candidate.mutator == "stmt.delete_assign"), "{source}");
    }
}

#[test]
fn byte_view_provenance_does_not_use_a_later_shadow_of_the_receiver() {
    for shadow in ["let source = \"text\";", "let source: &str = \"text\";"] {
        let source = format!(
            r"
            struct Source;
            struct Bytes(core::cell::Cell<usize>);
            impl Source {{
                fn as_bytes(&self) -> Bytes {{ Bytes(core::cell::Cell::new(0)) }}
            }}
            impl Bytes {{
                fn get(&self, _: usize) -> Option<&u8> {{
                    if self.0.replace(self.0.get() + 1) < 2 {{ Some(&b' ') }} else {{ None }}
                }}
            }}
            fn scan(source: Source) -> usize {{
                let bytes = source.as_bytes();
                {shadow}
                let mut i: usize = 0;
                while bytes.get(i).is_some_and(|byte| byte.is_ascii_whitespace()) {{ i += 1; }}
                i
            }}
            "
        );
        assert!(
            candidates(&source, "stmt.delete_assign")
                .iter()
                .any(|candidate| candidate.item_path.as_ref() == "scan" && candidate.mutator == "stmt.delete_assign"),
            "{shadow}"
        );
    }
}

#[test]
fn block_local_predicate_traits_prevent_byte_cursor_nontermination_proofs() {
    let source = r"
        fn scan(text: &str, mut i: usize) -> usize {
            static CALLS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
            trait Predicate { fn is_ascii_whitespace(self) -> bool; }
            impl Predicate for u8 {
                fn is_ascii_whitespace(self) -> bool {
                    CALLS.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 2
                }
            }
            let bytes = text.as_bytes();
            while i < bytes.len() && bytes[i].is_ascii_whitespace() { i += 1; }
            i
        }
    ";
    assert!(
        candidates(source, "stmt.delete_assign")
            .iter()
            .any(|candidate| candidate.item_path.as_ref() == "scan" && candidate.mutator == "stmt.delete_assign")
    );
}

#[test]
fn genuine_byte_views_keep_their_provenance_after_receiver_shadowing() {
    let source = r"
        fn scan(source: &str, mut i: usize) {
            let bytes = source.as_bytes();
            let source = 7;
            while bytes.get(i).is_some_and(|byte| byte.is_ascii_whitespace()) { i += 1; }
        }
    ";
    let found = candidates(source, "stmt.delete_assign,literal.int_increment");
    assert!(!found.iter().any(|candidate| candidate.mutator == "stmt.delete_assign"));
    assert!(
        found
            .iter()
            .any(|candidate| candidate.mutator == "literal.int_increment" && candidate.replacement == "2")
    );
}

#[test]
fn byte_queries_support_closed_closures_and_standard_predicate_paths() {
    for predicate in ["|b| b.is_ascii_whitespace()", "u8::is_ascii_whitespace"] {
        let source =
            format!("fn scan(text:&str,mut i:usize){{let bytes=text.as_bytes();while bytes.get(i).is_some_and({predicate}){{i+=1;}}}}");
        assert!(
            !candidates(&source, "stmt.delete_assign")
                .iter()
                .any(|candidate| candidate.mutator == "stmt.delete_assign"),
            "{predicate}"
        );
        let unknown = source.replace(predicate, "|b| unknown(b)");
        assert!(
            candidates(&unknown, "stmt.delete_assign")
                .iter()
                .any(|candidate| candidate.mutator == "stmt.delete_assign")
        );
    }
}

#[test]
fn stationary_indexed_peeks_are_omitted_without_removing_consuming_edits() {
    let source = "fn scan(text:&str){let mut iter=text.char_indices().peekable();while let Some(&(_,c))=iter.peek(){if c.is_ascii_whitespace(){iter.next();}else{break;}}}";
    let found = candidates(source, "stmt.delete_call,loop.delete_break,loop.break_to_continue,cond.negate");
    assert!(!found.iter().any(|candidate| candidate.mutator == "stmt.delete_call"));
    assert!(!found.iter().any(|candidate| candidate.mutator == "loop.delete_break"));
    assert!(!found.iter().any(|candidate| candidate.mutator == "loop.break_to_continue"));
    assert!(found.iter().any(|candidate| candidate.mutator == "cond.negate"));
}

#[test]
fn indexed_iterator_aliases_and_pattern_shadows_require_positive_evidence() {
    let source = "type Indices<'a>=std::iter::Peekable<std::str::CharIndices<'a>>;\
        fn scan(iter:&mut Indices<'_>){while let Some(&(_,c))=iter.peek(){if c.is_whitespace(){iter.next();}else{break;}}}";
    assert!(
        !candidates(source, "stmt.delete_call")
            .iter()
            .any(|candidate| candidate.mutator == "stmt.delete_call")
    );
    for unknown in [
        source.replace("std::str::CharIndices<'a>", "foreign::CharIndices<'a>"),
        source
            .replace("iter:&mut Indices<'_>", "iter:&mut Indices<'_>, text:&str")
            .replace("(_,c)", "(_,text)")
            .replace("c.is_whitespace()", "text.is_whitespace()"),
        source.replace("c.is_whitespace()", "unknown(c)"),
    ] {
        assert!(
            candidates(&unknown, "stmt.delete_call")
                .iter()
                .any(|candidate| candidate.mutator == "stmt.delete_call"),
            "{unknown}"
        );
    }
}

#[test]
fn shrinking_slice_proofs_preserve_advancing_and_unknown_effect_mutants() {
    let source = "fn scan(mut rest:&str, mut out:String){while let Some(index)=rest.find(\"?>\"){out.push_str(&rest[..=index]);rest=&rest[index+1..];}}";
    let found = candidates(
        source,
        "stmt.delete_assign,literal.int_increment,literal.int_decrement,arith.add_to_sub",
    );
    assert!(!found.iter().any(|candidate| candidate.mutator == "stmt.delete_assign"));
    assert!(found.iter().any(|candidate| candidate.mutator == "literal.int_increment"));
    assert!(found.iter().any(|candidate| candidate.mutator == "arith.add_to_sub"));
    let unknown = source.replace("out.push_str(&rest[..=index]);", "observe(rest);");
    assert!(
        candidates(&unknown, "stmt.delete_assign")
            .iter()
            .any(|candidate| candidate.mutator == "stmt.delete_assign")
    );
}

#[test]
fn shrinking_slice_proofs_retain_mutations_with_shared_receiver_append_traits() {
    let source = r#"
        static CALLS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
        trait Append { fn push_str(&self, text: &str); }
        impl Append for String {
            fn push_str(&self, _: &str) {
                assert!(CALLS.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 2);
            }
        }
        fn scan(mut rest: &str, mut out: String) {
            while let Some(index) = rest.find("?>") {
                out.push_str(&rest[..=index]);
                rest = &rest[index + 1..];
            }
        }
    "#;
    let found = candidates(source, "stmt.delete_assign");
    assert!(
        found
            .iter()
            .any(|candidate| candidate.item_path.as_ref() == "scan" && candidate.mutator == "stmt.delete_assign"),
        "{found:?}"
    );
}

#[test]
fn resolved_cursor_helpers_omit_only_stationary_arguments() {
    let source = "mod helpers {pub fn advance(i:&mut usize,n:usize){*i+=n;}pub fn lt(i:usize,n:usize)->bool{i<n}}\
        fn scan(text:&str,mut i:usize){let bytes=text.as_bytes();while helpers::lt(i,bytes.len()){helpers::advance(&mut i,1);}}";
    let found = candidates(source, "literal.int_decrement,literal.int_increment,stmt.delete_call");
    assert!(
        !found
            .iter()
            .any(|candidate| candidate.item_path.as_ref() == "scan" && candidate.mutator == "literal.int_decrement")
    );
    assert!(
        !found
            .iter()
            .any(|candidate| candidate.item_path.as_ref() == "scan" && candidate.mutator == "stmt.delete_call")
    );
    assert!(
        found
            .iter()
            .any(|candidate| candidate.item_path.as_ref() == "scan" && candidate.mutator == "literal.int_increment")
    );
    for unknown in [
        source.replace("*i+=n;", "unknown(i,n);"),
        source.replace("pub fn advance", "#[unknown] pub fn advance"),
        source
            .replace("helpers::advance(&mut i,1)", "callback(&mut i,1)")
            .replace("mut i:usize", "mut i:usize,callback:impl Fn(&mut usize,usize)"),
    ] {
        assert!(
            candidates(&unknown, "literal.int_decrement")
                .iter()
                .any(|candidate| candidate.item_path.as_ref() == "scan")
        );
    }
}

#[test]
fn resolved_helpers_require_declaration_scope_numeric_names() {
    use crate::ops::collect::{Defaults, collect_with};

    let cfg = CfgSet::unconditional();
    let selection = Selection::parse("stmt.delete_assign").unwrap();
    for declaration in ["type u8 = u16;", "use core::primitive::u16 as u8;", ""] {
        let helper = format!("{declaration} pub fn step() -> u16 {{ (256u16 as u8) as u16 }}");
        for separate in [false, true] {
            let source = format!(
                "{} use helpers::step;
                 fn scan() -> u16 {{
                     let mut i: u16 = 0;
                     while i < 500 {{ i += 1; i += step(); }}
                     i
                 }}",
                if separate {
                    "mod helpers;".into()
                } else {
                    format!("mod helpers {{ {helper} }}")
                }
            );
            let file = SourceFile::parse("lib.rs", source).unwrap();
            let mut defaults = Defaults::of_source_in(file.ast(), &cfg, "lib.rs");
            if separate {
                let helper = SourceFile::parse("helpers.rs", helper.clone()).unwrap();
                defaults.absorb(Defaults::of_source_in(helper.ast(), &cfg, "helpers.rs"));
                defaults.bind_sources(&[
                    ("lib.rs".into(), "lib.rs".into(), Vec::new()),
                    ("helpers.rs".into(), "lib.rs".into(), vec!["helpers".into()]),
                ]);
            }
            let found = collect_with(&file, &selection, &cfg, &defaults);
            assert_eq!(
                found
                    .iter()
                    .any(|candidate| candidate.item_path.as_ref() == "scan" && file.slice(&candidate.span) == "i += 1;"),
                !declaration.is_empty(),
                "{declaration}, separate={separate}: {found:?}"
            );
        }
    }
}

#[test]
fn scalar_predicate_loops_retain_progress_mutations_when_dispatch_is_stateful() {
    let source = r"
        use core::sync::atomic::{AtomicU8, Ordering};
        static CALLS: AtomicU8 = AtomicU8::new(0);
        trait Predicate { fn is_ascii_whitespace(self) -> bool; }
        impl Predicate for u8 {
            fn is_ascii_whitespace(self) -> bool {
                CALLS.fetch_add(1, Ordering::Relaxed) < 3
            }
        }
        fn scan(byte: u8) -> usize {
            let mut i: usize = 0;
            while byte.is_ascii_whitespace() { i += 1; }
            i
        }";
    let file = SourceFile::parse("progress.rs", source.into()).unwrap();
    let found = collect_in(&file, &Selection::parse("stmt.delete_assign").unwrap(), &CfgSet::unconditional());
    assert!(
        found
            .iter()
            .any(|candidate| candidate.item_path.as_ref() == "scan" && file.slice(&candidate.span) == "i += 1;"),
        "{found:?}"
    );
}

#[test]
fn resolved_helpers_retain_mutations_with_stateful_predicate_dispatch() {
    let source = r"
        mod helpers {
            use core::sync::atomic::{AtomicU8, Ordering};
            static CALLS: AtomicU8 = AtomicU8::new(0);
            trait Predicate { fn is_ascii_whitespace(self) -> bool; }
            impl Predicate for u8 {
                fn is_ascii_whitespace(self) -> bool {
                    CALLS.fetch_add(1, Ordering::Relaxed) < 3
                }
            }
            pub fn keep() -> bool { (b' ').is_ascii_whitespace() }
        }
        fn scan() {
            let mut i: usize = 0;
            while helpers::keep() { i += 1; }
        }";
    let found = candidates(source, "stmt.delete_assign");
    assert!(found.iter().any(|candidate| candidate.item_path.as_ref() == "scan"), "{found:?}");
}

#[test]
fn resolved_helpers_retain_mutations_with_shadowed_default() {
    let source = r"
        mod helpers {
            struct Default;
            impl Default { fn default() -> u8 { 1 } }
            pub fn step() -> u8 { Default::default() }
        }
        fn scan() -> u8 {
            let mut i: u8 = 0;
            while i < 9 { i += 1; i += helpers::step(); }
            i
        }";
    let file = SourceFile::parse("progress.rs", source.into()).unwrap();
    let found = collect_in(&file, &Selection::parse("stmt.delete_assign").unwrap(), &CfgSet::unconditional());
    assert!(
        found
            .iter()
            .any(|candidate| candidate.item_path.as_ref() == "scan" && file.slice(&candidate.span) == "i += 1;"),
        "{found:?}"
    );
}

#[test]
fn resource_helpers_require_resolved_skip_attribute_identity() {
    use crate::ops::collect::{Defaults, ResourceDependency, collect_with};
    let source = "#[cfg_attr(test, mutations::skip)] fn advance(i:&mut usize,n:usize){*i+=n;}\
        fn scan(text:&str,mut i:usize){let bytes=text.as_bytes();while i<bytes.len(){advance(&mut i,1);}}";
    let cfg = CfgSet::parse("").with_test();
    let file = SourceFile::parse("lib.rs", source.into()).unwrap();
    let selection = Selection::parse("literal.int_decrement").unwrap();
    for (version, registry, closed) in [
        ("0.0.4", true, true),
        ("0.0.3", true, true),
        ("0.0.4", false, true),
        ("0.0.4", true, false),
    ] {
        let mut defaults = Defaults::of_source_in(file.ast(), &cfg, "lib.rs");
        defaults.bind_sources(&[("lib.rs".into(), "lib.rs".into(), Vec::new())]);
        defaults.bind_resource_dependencies(&[ResourceDependency {
            crate_root: "lib.rs".into(),
            import_name: "mutations".into(),
            package_id: format!("mutants@{version}"),
            package_name: "mutants".into(),
            version: version.into(),
            source: if registry {
                "registry+https://github.com/rust-lang/crates.io-index".into()
            } else {
                "path+file:///replacement".into()
            },
            features: Vec::new(),
            registry_closure: closed,
            library_root: None,
        }]);
        let found = collect_with(&file, &selection, &cfg, &defaults);
        assert_eq!(
            found.iter().any(|candidate| candidate.item_path.as_ref() == "scan"),
            !(version == "0.0.4" && registry && closed),
            "{version} {registry} {closed}: {found:?}"
        );
    }

    assert!(
        candidates(source, "literal.int_decrement")
            .iter()
            .any(|candidate| candidate.item_path.as_ref() == "scan")
    );
}

#[test]
fn helper_mutations_in_loop_conditions_remain_eligible() {
    use crate::ops::collect::{Defaults, collect_with};

    let cfg = CfgSet::unconditional();
    let source = "fn step(n:usize)->usize{n+1} fn scan(mut i:usize,n:usize)->usize{while i<step(n){i+=step(0);}i}";
    let file = SourceFile::parse("lib.rs", source.into()).unwrap();
    let mut defaults = Defaults::of_source_in(file.ast(), &cfg, "lib.rs");
    defaults.bind_sources(&[("lib.rs".into(), "lib.rs".into(), Vec::new())]);
    let found = collect_with(&file, &Selection::parse("literal.int_decrement").unwrap(), &cfg, &defaults);
    assert!(
        found
            .iter()
            .any(|candidate| candidate.item_path.as_ref() == "step" && candidate.replacement == "0"),
        "{found:?}"
    );
}

#[test]
fn helper_mutations_with_multiple_callee_spellings_remain_eligible() {
    use crate::ops::collect::{Defaults, collect_with};

    let cfg = CfgSet::unconditional();
    let selection = Selection::parse("arith.add_to_sub").unwrap();
    for callee in ["self::step", "crate::step"] {
        let source = format!("fn step(i:i8)->i8{{i+1}}fn scan()->i8{{let mut i:i8=3;while i>0&&i<6{{i=step(i);i={callee}(i);}}i}}");
        let file = SourceFile::parse("lib.rs", source).unwrap();
        let mut defaults = Defaults::of_source_in(file.ast(), &cfg, "lib.rs");
        defaults.bind_sources(&[("lib.rs".into(), "lib.rs".into(), Vec::new())]);
        let found = collect_with(&file, &selection, &cfg, &defaults);
        assert!(
            found
                .iter()
                .any(|candidate| candidate.item_path.as_ref() == "step" && candidate.mutator == "arith.add_to_sub"),
            "{callee}: {found:?}"
        );
    }
}

#[test]
fn helper_body_mutations_require_complete_callers_and_preserve_finite_uses() {
    use crate::ops::collect::{Defaults, collect_with};
    let cfg = CfgSet::unconditional();
    let selection = Selection::parse("literal.int_decrement,literal.int_increment,stmt.delete_assign").unwrap();
    for helper in [
        "fn step(i:&mut usize){*i+=1;}fn scan(text:&str,mut i:usize){let bytes=text.as_bytes();while i<bytes.len(){step(&mut i);}}",
        "fn step(i:usize)->usize{i+1}fn scan(text:&str,mut i:usize){let bytes=text.as_bytes();while i<bytes.len(){i=step(i);}}",
    ] {
        for (suffix, closed) in [
            ("", true),
            ("fn once(mut i:usize){step(&mut i);}", false),
            ("fn escape(){let callback=step;}", false),
            ("#[derive(Clone)]struct Data;", false),
        ] {
            let suffix = if helper.contains("->usize") {
                suffix.replace("step(&mut i)", "step(i)")
            } else {
                suffix.into()
            };
            let file = SourceFile::parse("lib.rs", format!("{helper}{suffix}")).unwrap();
            let mut defaults = Defaults::of_source_in(file.ast(), &cfg, "lib.rs");
            defaults.bind_sources(&[("lib.rs".into(), "lib.rs".into(), Vec::new())]);
            defaults.alias_source("lib.rs", "report.rs");
            let found = collect_with(&file, &selection, &cfg, &defaults);
            assert_eq!(
                found
                    .iter()
                    .any(|candidate| candidate.item_path.as_ref() == "step" && candidate.mutator == "literal.int_decrement"),
                !closed,
                "{helper}{suffix}: {found:?}"
            );
            assert!(
                found
                    .iter()
                    .any(|candidate| candidate.item_path.as_ref() == "step" && candidate.mutator == "literal.int_increment")
            );
            assert!(
                collect_in(&file, &selection, &cfg)
                    .iter()
                    .any(|candidate| candidate.item_path.as_ref() == "step" && candidate.mutator == "literal.int_decrement")
            );
        }
    }
}

#[test]
fn parenthesized_receiver_types_keep_owned_output_fields_stationary() {
    // Deleting the assignment that advances `rest` leaves a loop that only grows the owned buffer.
    for (self_type, receiver, buffer) in [
        ("Writer", "&mut self", "self"),
        ("(Writer)", "&mut self", "self"),
        ("Writer", "writer: &mut (Writer)", "writer"),
        ("Writer", "writer: (&mut Writer)", "writer"),
    ] {
        let source = format!(
            "struct Writer{{buf:String}}impl {self_type}{{fn scan({receiver},mut rest:&str){{while let Some(index)=rest.find(\"?>\"){{{buffer}.buf.push_str(&rest[..=index]);{buffer}.buf.push(' ');rest=&rest[index+1..];}}}}}}"
        );
        assert!(
            !candidates(&source, "stmt.delete_assign")
                .iter()
                .any(|candidate| candidate.mutator == "stmt.delete_assign"),
            "{self_type}: {receiver}"
        );
    }
}

#[test]
fn parenthesized_collection_types_keep_cursor_progress_proofs() {
    // Deleting the advancing assignment leaves a loop that never ends.
    let characters = "while index < end && values[index] == 'x' { index += 1; } index";
    let bytes = "while index < values.len() && values[index].is_ascii_whitespace() { index += 1; } index";
    for (self_type, body) in [
        ("Vec<char>", characters),
        ("(Vec<char>)", characters),
        ("[u8]", bytes),
        ("([u8])", bytes),
    ] {
        let body = body.replace("values", "self");
        let source = format!(
            "trait Scan {{ fn scan(&self, index: usize, end: usize) -> usize; }} impl Scan for {self_type} {{ fn scan(&self, mut index: usize, end: usize) -> usize {{ {body} }} }}"
        );
        let found = candidates(&source, "stmt.delete_assign");
        assert!(found.is_empty(), "{self_type}: {found:?}");
    }
    for (parameter, body) in [
        ("&Vec<char>", characters),
        ("&(Vec<char>)", characters),
        ("(&Vec<char>)", characters),
        ("&[u8]", bytes),
        ("&([u8])", bytes),
        ("(&[u8])", bytes),
    ] {
        let source = format!("fn scan(values: {parameter}, mut index: usize, end: usize) -> usize {{ {body} }}");
        let found = candidates(&source, "stmt.delete_assign");
        assert!(found.is_empty(), "{parameter}: {found:?}");
    }
}

#[test]
fn parenthesized_shared_receiver_types_keep_collection_field_cursor_proofs() {
    // Deleting the advancing assignment leaves a loop that never ends. A collection field enters the proof
    // only through a shared reference, so the mutable forms keep the mutant.
    for (parameter, deletions) in [("&Text", 0), ("&(Text)", 0), ("(&Text)", 0), ("&mut Text", 1), ("(&mut Text)", 1)] {
        let source = format!(
            "struct Text {{ values: Vec<char> }} fn scan(text: {parameter}, mut index: usize, end: usize) -> usize {{ while index < end && text.values[index] == 'x' {{ index += 1; }} index }}"
        );
        let found = candidates(&source, "stmt.delete_assign");
        assert_eq!(found.len(), deletions, "{parameter}: {found:?}");
    }
}

#[test]
fn borrowed_slice_zero_steps_and_owned_output_fields_are_proven_stationary() {
    let source = "struct Writer{buf:String}impl Writer{fn scan(&mut self,mut rest:&str){while let Some(index)=rest.find(\"?>\"){self.buf.push_str(&rest[..=index]);self.buf.push(' ');rest=&rest[0..];}}}";
    let found = candidates(source, "stmt.delete_assign");
    // The original already stalls, so deleting its assignment is not a new resource failure.
    assert!(found.iter().any(|candidate| candidate.mutator == "stmt.delete_assign"));
    let source = source.replace("rest[0..]", "rest[index+1..]");
    assert!(
        !candidates(&source, "stmt.delete_assign")
            .iter()
            .any(|candidate| candidate.mutator == "stmt.delete_assign")
    );
    let empty = source.replace("find(\"?>\")", "find(\"\")");
    assert!(
        candidates(&empty, "stmt.delete_assign")
            .iter()
            .any(|candidate| candidate.mutator == "stmt.delete_assign")
    );
}
