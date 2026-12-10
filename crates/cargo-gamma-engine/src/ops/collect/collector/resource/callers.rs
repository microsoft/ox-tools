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
            span.start <= candidate.span.start && candidate.span.end <= span.end
        }) else {
            return true;
        };
        let Some(sites) = references
            .sites
            .get(&function.sig.ident.to_string())
            .filter(|sites| !sites.is_empty() && sites.len() <= 64)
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
}
