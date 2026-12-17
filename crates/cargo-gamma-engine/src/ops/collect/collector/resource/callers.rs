// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::ops::Range;

use quote::ToTokens as _;
use syn::visit::{self, Visit};
use syn::{Expr, ItemFn};

use super::LoopProof;
use crate::HashMap;
use crate::ops::collect::Candidate;
use crate::parse::{Extent as _, SourceFile};

struct References {
    functions: Vec<ItemFn>,
    sites: HashMap<String, Vec<(Range<usize>, String)>>,
    remaining: usize,
    valid: bool,
}

#[expect(clippy::renamed_function_params, reason = "syn names all visitor parameters i")]
impl<'ast> Visit<'ast> for References {
    fn visit_item_fn(&mut self, function: &'ast ItemFn) {
        if self.functions.len() == 64 {
            self.valid = false;
            return;
        }
        if super::fixed::helpers::eligible(function)
            && function.extent().byte_range().len() <= 1024
            && matches!(function.vis, syn::Visibility::Inherited)
        {
            self.functions.push(function.clone());
        }
        visit::visit_item_fn(self, function);
    }

    fn visit_expr(&mut self, expression: &'ast Expr) {
        if self.remaining == 0 {
            self.valid = false;
            return;
        }
        self.remaining -= 1;
        visit::visit_expr(self, expression);
    }

    fn visit_expr_path(&mut self, path: &'ast syn::ExprPath) {
        let last = path
            .path
            .segments
            .last()
            .expect("paths visited from a parsed source file have at least one segment");
        self.sites
            .entry(last.ident.to_string())
            .or_default()
            .push((path.extent().byte_range(), path.to_token_stream().to_string()));
    }

    fn visit_item_use(&mut self, _: &'ast syn::ItemUse) {
        self.valid = false;
    }

    fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
        if module.content.is_none() {
            self.valid = false;
            return;
        }
        visit::visit_item_mod(self, module);
    }

    fn visit_macro(&mut self, _: &'ast syn::Macro) {
        self.valid = false;
    }

    fn visit_attribute(&mut self, attribute: &'ast syn::Attribute) {
        if attribute.path().is_ident("derive")
            || !crate::ops::collect::resource_namespaces::declaration_attributes(std::slice::from_ref(attribute))
        {
            self.valid = false;
        }
    }
}

pub(in super::super) fn retain(file: &SourceFile, candidates: &mut Vec<Candidate>, proofs: &[LoopProof]) {
    let mut references = References {
        functions: Vec::new(),
        sites: HashMap::default(),
        remaining: 4096,
        valid: true,
    };
    references.visit_file(&file.ast);
    if !references.valid {
        return;
    }
    candidates.retain(|candidate| {
        let Some(function) = references.functions.iter().find(|function| {
            let span = function.extent().byte_range();
            (
                // #[gamma::skip(relational.le_to_lt, tag = "equivalent", reason = "Collection mutates function bodies and their contained syntax, not the leading function declaration or its attributes. Every contained candidate therefore starts strictly after the function starts.")]
                span.start <= candidate.span.start
            ) && candidate.span.end <= span.end
        }) else {
            return true;
        };
        let Some(sites) = references.sites.get(&function.sig.ident.to_string()).filter(|sites|
                // #[gamma::skip(logical.and_remove_left, tag = "equivalent", reason = "The inventory creates each entry with an immediate push and never removes references, so every stored reference list is nonempty.")]
                !sites.is_empty() && sites.len() <= 64)
        else {
            return true;
        };
        let original = function.to_token_stream().to_string();
        let span = function.extent().byte_range();
        let mut text = file.slice(&span).to_owned();
        text.replace_range(
            candidate.span.start - span.start..candidate.span.end - span.start,
            &candidate.replacement,
        );
        if text.len() > 2048 {
            return true;
        }
        let Ok(mutated) = syn::parse_str::<ItemFn>(&text) else {
            return true;
        };
        !sites.iter().all(|(site, callee)| {
            proofs.iter().any(|proof| {
                matches!(&proof.original, Expr::While(expression) if {
                    let body = expression.body.extent().byte_range();
                    body.start <= site.start && site.end <= body.end
                }) && proof
                    .helpers
                    .get(callee)
                    .is_some_and(|helper| helper.to_token_stream().to_string() == original)
                    && proof.omits_helper(callee, &mutated)
            })
        })
    });
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::super::Binding;
    use super::*;
    use crate::cfg::CfgSet;
    use crate::ops::collect::collect_in;
    use crate::ops::registry::Selection;

    #[test]
    fn helper_reference_inventory_requires_closed_sources_within_its_budgets() {
        let functions = (0..65).map(|index| format!("fn f{index}(){{}}")).collect::<Vec<_>>();
        for (source, valid, count) in [
            (functions[..64].concat(), true, 64),
            (functions.concat(), false, 64),
            (format!("fn f(){{[{}];}}", "0,".repeat(4096)), false, 0),
            ("mod missing;".into(), false, 0),
            ("use foreign::helper;".into(), false, 0),
            ("unknown!();".into(), false, 0),
        ] {
            let mut references = References {
                functions: Vec::new(),
                sites: HashMap::default(),
                remaining: 4096,
                valid: true,
            };
            references.visit_file(&syn::parse_file(&source).unwrap());
            assert_eq!(references.valid, valid);
            assert_eq!(references.functions.len(), count);
        }
    }

    #[test]
    fn helper_reference_inventory_traverses_inline_modules_and_classifies_attributes() {
        for (source, valid) in [
            ("mod inner{fn helper(){target();}}", true),
            ("#[allow(dead_code)] fn helper(){target();}", true),
            ("#[derive(Clone)] struct Helper;", false),
            ("#[transform] fn helper(){}", false),
        ] {
            let mut references = References {
                functions: Vec::new(),
                sites: HashMap::default(),
                remaining: 4096,
                valid: true,
            };
            references.visit_file(&syn::parse_file(source).unwrap());
            assert_eq!(references.valid, valid, "{source}");
            if valid {
                assert_eq!(references.functions.len(), 1, "{source}");
                assert_eq!(references.sites["target"].len(), 1, "{source}");
            }
        }
        for (remaining, valid) in [(0, false), (1, false), (2, false), (3, true)] {
            let mut references = References {
                functions: Vec::new(),
                sites: HashMap::default(),
                remaining,
                valid: true,
            };
            references.visit_expr(&syn::parse_str("left + right").unwrap());
            assert_eq!(references.valid, valid, "budget={remaining}");
        }
    }

    #[test]
    fn helper_reference_inventory_only_admits_small_private_functions_with_supported_bodies() {
        let empty = "fn helper(){}";
        for (source, admitted) in [
            (empty.into(), true),
            ("pub fn helper(){}".into(), false),
            ("pub(crate) fn helper(){}".into(), false),
            ("unsafe fn helper(){}".into(), false),
            ("async fn helper(){}".into(), false),
            ("fn helper<T>(){}".into(), false),
            ("fn helper(){let value=1;value;}".into(), false),
        ]
        .into_iter()
        .chain((1023..=1025).map(|size| {
            let source = format!("fn helper(){{{}}}", " ".repeat(size - empty.len()));
            assert_eq!(source.len(), size);
            (source, size <= 1024)
        })) {
            let mut references = References {
                functions: Vec::new(),
                sites: HashMap::default(),
                remaining: 4096,
                valid: true,
            };
            references.visit_file(&syn::parse_file(&source).unwrap());
            assert!(references.valid, "{source}");
            assert_eq!(
                references
                    .functions
                    .iter()
                    .map(|function| function.sig.ident.to_string())
                    .collect::<Vec<_>>(),
                if admitted { vec!["helper"] } else { Vec::new() },
                "{source}"
            );
        }
    }

    #[test]
    fn helper_mutations_remain_scheduled_when_replacements_exceed_the_closed_grammar() {
        let file = SourceFile::parse("fixture.rs", "fn step()->usize{1} fn scan()->usize{step()}".into()).unwrap();
        let selection = Selection::parse("literal.int_increment").unwrap();
        let originals = collect_in(&file, &selection, &CfgSet::unconditional());
        assert_eq!(originals.len(), 1);
        for replacement in ["(".into(), "1".repeat(2049)] {
            let mut candidates = originals.clone();
            candidates[0].replacement = replacement.as_str().into();
            retain(&file, &mut candidates, &[]);
            assert_eq!(candidates.len(), 1);
            assert_eq!(candidates[0].span, originals[0].span);
            assert_eq!(candidates[0].mutator, originals[0].mutator);
            assert_eq!(candidates[0].replacement, replacement);
        }
    }

    #[test]
    fn helper_hazards_require_all_bounded_references_inside_matching_loop_proofs() {
        let helper = "fn step(i:&mut usize){*i+=1;}";
        let cases = [0, 1, 2]
            .into_iter()
            .flat_map(|sites| [false, true].map(|escaped| (sites, escaped, None)))
            .chain((2047..=2049).map(|size| (1, false, Some(size))));
        for (sites, escaped, size) in cases {
            let body = if sites == 0 {
                "index+=1;".to_owned()
            } else {
                "step(&mut index);".repeat(sites)
            };
            let outside = if escaped { "step(&mut index);" } else { "" };
            let file = SourceFile::parse(
                "fixture.rs",
                format!(
                    "pub fn before()->usize{{9}}{helper}pub fn after()->usize{{9}}\
                     fn scan(){{let mut index=0usize;while index<3{{{body}}}{outside}}}"
                ),
            )
            .unwrap();
            let mut candidates = collect_in(&file, &Selection::parse("literal.int_increment").unwrap(), &CfgSet::unconditional());
            let at = candidates.iter().position(|candidate| &*candidate.item_path == "step").unwrap();
            candidates[at].replacement = size.map_or_else(
                || "0".into(),
                |size| {
                    let length = size - (helper.len() - candidates[at].span.len());
                    format!("0/*{}*/", " ".repeat(length - 5)).into()
                },
            );
            let syn::Item::Fn(function) = file.ast.items.last().unwrap() else {
                unreachable!()
            };
            let syn::Stmt::Expr(expression, _) = &function.block.stmts[1] else {
                unreachable!()
            };
            let proof = LoopProof::new(expression, HashMap::from_iter([("index".into(), Binding::Integer)]), true)
                .unwrap()
                .initializers(&file.ast);
            let unrelated = LoopProof::new(&syn::parse_str("while false {}").unwrap(), HashMap::default(), true).unwrap();
            let omitted = sites > 0 && sites <= 64 && !escaped && size.is_none_or(|size| size <= 2048);
            let expected = candidates
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != at || !omitted)
                .map(|(_, candidate)| candidate.span.clone())
                .collect::<Vec<_>>();
            retain(&file, &mut candidates, &[unrelated, proof]);
            assert_eq!(
                candidates.iter().map(|candidate| candidate.span.clone()).collect::<Vec<_>>(),
                expected,
                "sites={sites}, escaped={escaped}, size={size:?}"
            );
        }
    }

    #[test]
    fn helper_hazard_reference_limit_applies_across_independent_loops() {
        for sites in [63, 64, 65] {
            let file = SourceFile::parse(
                "fixture.rs",
                format!(
                    "fn step(i:&mut usize){{*i+=1;}}{}",
                    (0..63)
                        .map(|index| format!(
                            "fn scan{index}(){{let mut index=0usize;while index<3{{{}}}}}",
                            "step(&mut index);".repeat(if index == 0 { sites - 62 } else { 1 })
                        ))
                        .collect::<Vec<_>>()
                        .concat()
                ),
            )
            .unwrap();
            let mut candidates = collect_in(&file, &Selection::parse("literal.int_increment").unwrap(), &CfgSet::unconditional());
            candidates.retain(|candidate| &*candidate.item_path == "step");
            assert_eq!(candidates.len(), 1);
            candidates[0].replacement = "0".into();
            let proofs = file
                .ast
                .items
                .iter()
                .skip(1)
                .map(|item| {
                    let syn::Item::Fn(function) = item else { unreachable!() };
                    let syn::Stmt::Expr(expression, _) = &function.block.stmts[1] else {
                        unreachable!()
                    };
                    LoopProof::new(expression, HashMap::from_iter([("index".into(), Binding::Integer)]), true)
                        .unwrap()
                        .initializers(&file.ast)
                })
                .collect::<Vec<_>>();
            retain(&file, &mut candidates, &proofs);
            assert_eq!(candidates.is_empty(), sites <= 64, "sites={sites}");
        }
    }

    #[test]
    fn helper_hazards_require_matching_sources_and_a_complete_reference_inventory() {
        let source = "fn step(i:&mut usize){*i+=1;}fn scan(){let mut index=0usize;while index<3{step(&mut index);}}";
        let base = SourceFile::parse("fixture.rs", source.into()).unwrap();
        let mut originals = collect_in(&base, &Selection::parse("literal.int_increment").unwrap(), &CfgSet::unconditional());
        originals.retain(|candidate| &*candidate.item_path == "step");
        assert_eq!(originals.len(), 1);
        originals[0].replacement = "0".into();
        let syn::Item::Fn(function) = &base.ast.items[1] else {
            unreachable!()
        };
        let syn::Stmt::Expr(expression, _) = &function.block.stmts[1] else {
            unreachable!()
        };
        let proof = LoopProof::new(expression, HashMap::from_iter([("index".into(), Binding::Integer)]), true)
            .unwrap()
            .initializers(&base.ast);
        let mut mismatched = LoopProof::new(expression, HashMap::from_iter([("index".into(), Binding::Integer)]), true)
            .unwrap()
            .initializers(&base.ast);
        mismatched
            .helpers
            .insert("step".into(), syn::parse_str("fn step(i:&mut usize){*i+=2;}").unwrap());
        let mut candidates = originals.clone();
        retain(&base, &mut candidates, &[mismatched]);
        assert_eq!(candidates.len(), 1);

        let mut references = References {
            functions: Vec::new(),
            sites: HashMap::default(),
            remaining: usize::MAX,
            valid: true,
        };
        references.visit_file(&base.ast);
        let used = usize::MAX - references.remaining;
        for expressions in [4095, 4096, 4097] {
            let file = SourceFile::parse(
                "fixture.rs",
                format!("{source}pub fn unrelated(){{{}}}", "true;".repeat(expressions - used)),
            )
            .unwrap();
            let mut candidates = originals.clone();
            retain(&file, &mut candidates, std::slice::from_ref(&proof));
            assert_eq!(candidates.is_empty(), expressions <= 4096, "expressions={expressions}");
        }
    }

    #[test]
    fn helper_body_splices_can_end_at_the_function_end_boundary() {
        let file = SourceFile::parse(
            "fixture.rs",
            "fn step(i:&mut usize){*i+=1;}fn scan(){let mut index=0usize;while index<3{step(&mut index);}}".into(),
        )
        .unwrap();
        let mut candidates = collect_in(&file, &Selection::parse("fn_value.unit").unwrap(), &CfgSet::unconditional());
        candidates.retain(|candidate| &*candidate.item_path == "step");
        assert_eq!(candidates.len(), 1);
        candidates[0].replacement = "{}".into();
        let syn::Item::Fn(function) = &file.ast.items[1] else {
            unreachable!()
        };
        let syn::Stmt::Expr(expression, _) = &function.block.stmts[1] else {
            unreachable!()
        };
        let proof = LoopProof::new(expression, HashMap::from_iter([("index".into(), Binding::Integer)]), true)
            .unwrap()
            .initializers(&file.ast);
        retain(&file, &mut candidates, &[proof]);
        assert!(candidates.is_empty(), "{candidates:?}");
    }

    #[test]
    fn helper_omission_requires_a_new_hazard_not_an_already_stalled_loop() {
        for body in ["*i+=1;", ""] {
            let file = SourceFile::parse(
                "fixture.rs",
                format!("fn step(i:&mut usize){{{body}}}fn scan(){{let mut index=0usize;while index<3{{step(&mut index);}}}}"),
            )
            .unwrap();
            let syn::Item::Fn(function) = &file.ast.items[1] else {
                unreachable!()
            };
            let syn::Stmt::Expr(expression, _) = &function.block.stmts[1] else {
                unreachable!()
            };
            let proof = LoopProof::new(expression, HashMap::from_iter([("index".into(), Binding::Integer)]), true)
                .unwrap()
                .initializers(&file.ast);
            assert_eq!(
                proof.omits_helper(
                    "step",
                    &syn::parse_quote!(
                        fn step(i: &mut usize) {}
                    )
                ),
                !body.is_empty(),
                "{body}"
            );
        }
    }
}
