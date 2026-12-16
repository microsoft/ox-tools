// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::cmp::Reverse;
use core::mem;
use core::ops::Range;

use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};
use syn::{Attribute, Meta, Token};

use super::{AssignedMutant, Node, attach};
use crate::HashMap;

#[derive(Default)]
struct Functions {
    bodies: Vec<(Range<usize>, bool)>,
    opaque: bool,
}

fn inert(meta: &Meta) -> bool {
    if meta.path().is_ident("cfg_attr") {
        return meta
            .require_list()
            .ok()
            .and_then(|list| list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated).ok())
            .is_some_and(|arguments| arguments.len() >= 2 && arguments.iter().skip(1).all(inert));
    }
    meta.path().get_ident().is_some_and(|name| {
        matches!(
            name.to_string().as_str(),
            "cfg" | "doc" | "allow" | "warn" | "deny" | "forbid" | "expect" | "inline" | "cold" | "must_use" | "track_caller"
        )
    })
}

fn transparent(attributes: &[Attribute]) -> bool {
    attributes.iter().all(|attribute| inert(&attribute.meta))
}

impl Functions {
    fn body(&mut self, signature: &syn::Signature, body: &syn::Block) {
        self.bodies.push((
            body.brace_token.span.join().byte_range(),
            !self.opaque && signature.constness.is_none(),
        ));
    }
}

impl<'ast> Visit<'ast> for Functions {
    fn visit_file(&mut self, i: &'ast syn::File) {
        self.opaque |= !transparent(&i.attrs);
        visit::visit_file(self, i);
    }

    fn visit_item(&mut self, i: &'ast syn::Item) {
        let previous = self.opaque;
        let attributes: &[Attribute] = match i {
            syn::Item::Fn(item) => &item.attrs,
            syn::Item::Mod(item) => &item.attrs,
            syn::Item::Impl(item) => &item.attrs,
            syn::Item::Trait(item) => &item.attrs,
            _ => &[],
        };
        self.opaque |= !transparent(attributes);
        visit::visit_item(self, i);
        self.opaque = previous;
    }

    fn visit_item_fn(&mut self, i: &'ast syn::ItemFn) {
        self.body(&i.sig, &i.block);
        visit::visit_item_fn(self, i);
    }

    fn visit_impl_item_fn(&mut self, i: &'ast syn::ImplItemFn) {
        let previous = self.opaque;
        self.opaque |= !transparent(&i.attrs);
        self.body(&i.sig, &i.block);
        visit::visit_impl_item_fn(self, i);
        self.opaque = previous;
    }

    fn visit_trait_item_fn(&mut self, i: &'ast syn::TraitItemFn) {
        let previous = self.opaque;
        self.opaque |= !transparent(&i.attrs);
        if let Some(body) = &i.default {
            self.body(&i.sig, body);
        }
        visit::visit_trait_item_fn(self, i);
        self.opaque = previous;
    }
}

pub(super) fn group(text: &str, mutants: &[&AssignedMutant<'_>], roots: &mut Vec<Node<'_>>) -> HashMap<u32, u32> {
    let parsed = crate::parse::shebang_as_whitespace(text);
    let Ok(file) = syn::parse_file(&parsed) else {
        return HashMap::default();
    };
    let mut functions = Functions::default();
    functions.visit_file(&file);
    functions.bodies.sort_by_key(|(span, _)| span.start);
    let mut groups: HashMap<usize, Vec<u32>> = HashMap::default();
    let mut remaining = functions.bodies.iter().enumerate().peekable();
    let mut active: Vec<usize> = Vec::new();
    for mutant in mutants {
        while let Some((index, (span, _))) = remaining.next_if(|(_, (span, _))| span.start <= mutant.span.start) {
            // #[gamma::skip(stmt.delete_call, relational.gt_to_ge, tag = "equivalent", reason = "This eager pruning only bounds storage; the next retain filters against the current mutant before ownership selection.")]
            active.retain(|&owner| functions.bodies[owner].0.end > span.start);
            active.push(index);
        }
        // #[gamma::skip(stmt.delete_call, relational.gt_to_ge, tag = "equivalent", reason = "Every supplied mutant has start < end. Expired bodies end at or before mutant.start, so the subsequent end-containment test cannot select them.")]
        active.retain(|&owner| functions.bodies[owner].0.end > mutant.span.start);
        let owner = active
            .iter()
            .rev()
            .copied()
            .find(|&index| mutant.span.end <= functions.bodies[index].0.end);
        if let Some(index) = owner
            && functions.bodies[index].1
        {
            groups.entry(index).or_default().push(mutant.ordinal.get());
        }
    }
    let mut membership = HashMap::default();
    let mut spans = Vec::with_capacity(groups.len());
    for (index, ordinals) in groups {
        let Some(id) = ordinals.iter().copied().min().filter(|id| *id != 0) else {
            continue;
        };
        spans.push((functions.bodies[index].0.clone(), id));
        membership.extend(ordinals.into_iter().map(|ordinal| (ordinal, id)));
    }
    spans.sort_unstable_by_key(|(span, _)| (span.start, Reverse(span.end)));
    merge(roots, spans);
    membership
}

fn flatten<'a>(nodes: Vec<Node<'a>>, flat: &mut Vec<Node<'a>>) {
    for mut node in nodes {
        let children = mem::take(&mut node.children);
        flat.push(node);
        flatten(children, flat);
    }
}

fn merge(nodes: &mut Vec<Node<'_>>, spans: Vec<(Range<usize>, u32)>) {
    let mut flat = Vec::new();
    flatten(mem::take(nodes), &mut flat);
    let mut originals = flat.into_iter().peekable();
    let mut functions = spans.into_iter().peekable();
    let mut stack: Vec<Node<'_>> = Vec::new();
    loop {
        // #[gamma::skip(loop.break_to_continue, loop.delete_break, tag = "timeout", reason = "Both iterators are exhausted, so continuing repeats the same empty peeks forever.")]
        let function_first = match (originals.peek(), functions.peek()) {
            (Some(node), Some((span, _))) => (span.start, Reverse(span.end)) <= (node.span.start, Reverse(node.span.end)),
            (None, Some(_)) => true,
            (Some(_), None) => false,
            (None, None) => break,
        };
        let node = if function_first {
            let (span, id) = functions.next().expect("function_first is true only when a function span remains");
            if let Some(node) = originals.peek_mut()
                && node.span == span
            {
                node.function = Some(id);
                continue;
            }
            Node {
                span,
                shape: crate::ops::collect::Shape::Block,
                mutants: Vec::new(),
                children: Vec::new(),
                function: Some(id),
            }
        } else {
            originals
                .next()
                .expect("function_first is false only when an original node remains")
        };
        while stack.last().is_some_and(|parent| node.span.start >= parent.span.end) {
            let finished = stack.pop().expect("the loop guard just found a parent on the same stack");
            attach(finished, &mut stack, nodes);
        }
        stack.push(node);
    }
    while let Some(finished) = stack.pop() {
        attach(finished, &mut stack, nodes);
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::fmt::Write as _;

    use super::*;
    use crate::ops::collect::Shape;
    use crate::schema::{Ordinal, instrument_with_function_guards};

    #[test]
    fn expressions_and_unscheduled_sites_do_not_supply_function_coverage() {
        for (text, ordinal, span) in [("1 + 2", 7, 0..1), ("fn f()->u32{1}", 0, 12..13)] {
            let site = AssignedMutant::from_parts(Ordinal::new(ordinal), &span, "0", Shape::Expr);
            let (_, _, groups) = instrument_with_function_guards(text, &[site]).unwrap();
            assert_eq!(groups, HashMap::default());
        }
        let mut nodes = Vec::new();
        merge(&mut nodes, vec![(0..2, 7)]);
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].span, 0..2);
        assert_eq!(nodes[0].function, Some(7));
    }

    #[test]
    fn merging_keeps_adjacent_roots_separate() {
        let mut nodes = vec![Node {
            span: 0..2,
            shape: Shape::Expr,
            mutants: Vec::new(),
            children: Vec::new(),
            function: None,
        }];
        merge(&mut nodes, vec![(2..4, 7)]);
        assert_eq!(nodes.len(), 2);
        assert!(nodes.iter().all(|node| node.children.is_empty()));
        assert_eq!(nodes[1].function, Some(7));
    }

    #[test]
    fn unscheduled_functions_do_not_discard_other_function_groups() {
        let text = "fn first() -> u32 { 17 } fn second() -> u32 { 23 }";
        let spans = ["17", "23"].map(|value| {
            let start = text.find(value).unwrap();
            start..start + 2
        });
        for ordinals in [[0, 1], [1, 0]] {
            let sites = [
                AssignedMutant::from_parts(Ordinal::new(ordinals[0]), &spans[0], "0", Shape::Expr),
                AssignedMutant::from_parts(Ordinal::new(ordinals[1]), &spans[1], "0", Shape::Expr),
            ];
            let (rendered, _, groups) = instrument_with_function_guards(text, &sites).unwrap();
            assert_eq!(groups, HashMap::from_iter([(1, 1)]), "{ordinals:?}");
            assert_eq!(rendered.matches("::gamma_rt::f(").count(), 1);
        }
    }

    #[test]
    fn function_groups_keep_nested_functions_separate_and_record_before_body_replacements() {
        let body = "{ fn inner() -> i32 { 42 } if flag { inner() } else { 7 } }";
        for (prefix, suffix) in [("", ""), ("impl Host {", "}"), ("trait Contract {", "}")] {
            let text = format!("{prefix}fn outer(flag: bool) -> i32 {body}{suffix}");
            let start = text.find(body).unwrap();
            let outer = start..start + body.len();
            let inner = text.find("42").unwrap()..text.find("42").unwrap() + 2;
            let branch = text.rfind('7').unwrap()..text.rfind('7').unwrap() + 1;
            let sites = [
                AssignedMutant::from_parts(Ordinal::new(8), &outer, "0", Shape::Block),
                AssignedMutant::from_parts(Ordinal::new(3), &inner, "0", Shape::Expr),
                AssignedMutant::from_parts(Ordinal::new(11), &branch, "0", Shape::Expr),
            ];
            let (rendered, guards, groups) = instrument_with_function_guards(&text, &sites).unwrap();
            assert_eq!(groups, HashMap::from_iter([(8, 8), (3, 3), (11, 8)]), "{prefix}");
            assert_eq!(guards.len(), 3);
            assert!(rendered.find("::gamma_rt::f(8u32)").unwrap() < rendered.find("::gamma_rt::a(8u32)").unwrap());
            assert_eq!(rendered.matches("::gamma_rt::f(").count(), 2);
            syn::parse_file(&rendered).expect("entry markers preserve function-body syntax");
        }
    }

    #[test]
    fn function_groups_sort_bodies_found_in_signatures_and_constants_before_the_outer_body() {
        for text in [
            "fn outer(value: [u8; { fn inner() -> usize { 42 } 1 }]) -> u8 { 7 }",
            "const VALUE: usize = { fn inner() -> usize { 42 } 1 }; fn outer() -> u8 { 7 }",
        ] {
            let inner = text.find("42").unwrap()..text.find("42").unwrap() + 2;
            let outer = text.rfind('7').unwrap()..text.rfind('7').unwrap() + 1;
            let sites = [
                AssignedMutant::from_parts(Ordinal::new(2), &inner, "0", Shape::Expr),
                AssignedMutant::from_parts(Ordinal::new(1), &outer, "0", Shape::Expr),
            ];
            let (rendered, _, groups) = instrument_with_function_guards(text, &sites).unwrap();
            assert_eq!(groups, HashMap::from_iter([(1, 1), (2, 2)]), "{text}");
            assert_eq!(rendered.matches("::gamma_rt::f(").count(), 2, "{text}");
            syn::parse_file(&rendered).expect("entry markers preserve functions declared in constant expressions");
        }
    }

    #[test]
    fn function_entry_precedes_a_conditional_first_mutation_site() {
        let text = "fn choose(flag: bool) -> u32 { if flag { 17 } else { 23 } }";
        let start = text.find("17").unwrap();
        let span = start..start + 2;
        let site = AssignedMutant::from_parts(Ordinal::new(1), &span, "0", Shape::Expr);
        let (rendered, _, groups) = instrument_with_function_guards(text, &[site]).unwrap();
        assert_eq!(groups, HashMap::from_iter([(1, 1)]));
        assert!(rendered.find("::gamma_rt::f(1u32)").unwrap() < rendered.find("if flag").unwrap());
    }

    #[test]
    fn unknown_attributes_and_const_functions_do_not_supply_negative_coverage() {
        let text = "const fn constant() -> u32 { 10 }
            #[custom] fn transformed() -> u32 { 20 }
            #[cfg_attr(unix, custom)] fn conditional() -> u32 { 30 }
            #[custom] impl Host { fn method() -> u32 { 40 } }
            fn ordinary() -> u32 { 50 }";
        let spans = ["10", "20", "30", "40", "50"].map(|value| text.find(value).unwrap()..text.find(value).unwrap() + value.len());
        let sites = spans
            .iter()
            .enumerate()
            .map(|(index, span)| AssignedMutant::from_parts(Ordinal::new(u32::try_from(index + 1).unwrap()), span, "0", Shape::Expr))
            .collect::<Vec<_>>();
        let (rendered, guards, groups) = instrument_with_function_guards(text, &sites).unwrap();
        assert_eq!(guards.len(), 5);
        assert_eq!(groups, HashMap::from_iter([(5, 5)]));
        assert_eq!(rendered.matches("::gamma_rt::f(").count(), 1);
    }

    #[test]
    fn inert_attributes_preserve_function_entry_coverage() {
        for attribute in [
            "cfg(any())",
            "doc = \"documentation\"",
            "allow(unused)",
            "warn(unused)",
            "deny(unused)",
            "forbid(unused)",
            "expect(unused)",
            "inline",
            "cold",
            "must_use",
            "track_caller",
            "cfg_attr(unix, inline)",
            "cfg_attr(custom_predicate, inline, cold)",
            "cfg_attr(unix, cfg_attr(windows, inline))",
        ] {
            let text = format!("#[{attribute}] fn annotated() -> u32 {{ 17 }}");
            let start = text.find("17").unwrap();
            let span = start..start + 2;
            let site = AssignedMutant::from_parts(Ordinal::new(1), &span, "0", Shape::Expr);
            let (rendered, _, groups) = instrument_with_function_guards(&text, &[site]).unwrap();
            assert_eq!(groups, HashMap::from_iter([(1, 1)]), "{attribute}");
            assert_eq!(rendered.matches("::gamma_rt::f(").count(), 1, "{attribute}");
        }
    }

    #[test]
    fn opaque_attributes_propagate_only_within_their_scope() {
        for (definition, member_covered, sibling_covered) in [
            ("#![doc = \"documentation\"] fn member() -> u32 { 17 }", true, true),
            ("#![custom] fn member() -> u32 { 17 }", false, false),
            ("#[custom] mod nested { fn member() -> u32 { 17 } }", false, true),
            ("mod nested { #![custom] fn member() -> u32 { 17 } }", false, true),
            ("#[inline] impl Host { fn member() -> u32 { 17 } }", true, true),
            ("impl Host { #[custom] fn member() -> u32 { 17 } }", false, true),
            ("impl Host { #[inline] fn member() -> u32 { 17 } }", true, true),
            ("impl Host { #[custom] fn ignored() {} fn member() -> u32 { 17 } }", true, true),
            ("#[custom] trait Contract { fn member() -> u32 { 17 } }", false, true),
            ("trait Contract { #[custom] fn member() -> u32 { 17 } }", false, true),
            ("trait Contract { #[inline] fn member() -> u32 { 17 } }", true, true),
            ("trait Contract { #[custom] fn ignored() {} fn member() -> u32 { 17 } }", true, true),
            ("trait Contract { fn required(); fn member() -> u32 { 17 } }", true, true),
            ("#[custom] fn outer() { fn member() -> u32 { 17 } }", false, true),
            ("#[cfg_attr] fn member() -> u32 { 17 }", false, true),
            ("#[cfg_attr = \"inline\"] fn member() -> u32 { 17 }", false, true),
            ("#[cfg_attr()] fn member() -> u32 { 17 }", false, true),
            ("#[cfg_attr(unix)] fn member() -> u32 { 17 }", false, true),
            ("#[cfg_attr(unix, custom, inline)] fn member() -> u32 { 17 }", false, true),
            ("#[cfg_attr(unix, inline, custom)] fn member() -> u32 { 17 }", false, true),
            ("#[cfg_attr(unix, inline, ?)] fn member() -> u32 { 17 }", false, true),
        ] {
            let text = format!("{definition} fn sibling() -> u32 {{ 23 }}");
            let spans = ["17", "23"].map(|value| {
                let start = text.find(value).unwrap();
                start..start + 2
            });
            let sites = [
                AssignedMutant::from_parts(Ordinal::new(1), &spans[0], "0", Shape::Expr),
                AssignedMutant::from_parts(Ordinal::new(2), &spans[1], "0", Shape::Expr),
            ];
            let (rendered, guards, groups) = instrument_with_function_guards(&text, &sites).unwrap();
            let expected = [(1, member_covered), (2, sibling_covered)]
                .into_iter()
                .filter_map(|(id, covered)| covered.then_some((id, id)))
                .collect::<HashMap<_, _>>();
            assert_eq!(groups, expected, "{definition}");
            assert_eq!(guards.len(), 2, "{definition}");
            assert_eq!(rendered.matches("::gamma_rt::f(").count(), expected.len(), "{definition}");
        }
    }

    #[test]
    fn disjoint_function_groups_keep_every_guard_and_membership() {
        let mut text = String::new();
        for id in 1..=128 {
            writeln!(text, "fn f{id}() -> u32 {{ {id} }}").unwrap();
        }
        let spans = (1..=128)
            .map(|id| {
                let literal = format!("{{ {id} }}");
                let start = text.find(&literal).unwrap() + 2;
                start..start + id.to_string().len()
            })
            .collect::<Vec<_>>();
        let sites = spans
            .iter()
            .enumerate()
            .map(|(index, span)| AssignedMutant::from_parts(Ordinal::new(u32::try_from(index + 1).unwrap()), span, "0", Shape::Expr))
            .collect::<Vec<_>>();
        let (rendered, guards, groups) = instrument_with_function_guards(&text, &sites).unwrap();
        assert_eq!(groups, (1..=128).map(|id| (id, id)).collect());
        let mut guarded = guards.keys().copied().collect::<Vec<_>>();
        guarded.sort_unstable();
        assert_eq!(guarded, (1..=128).collect::<Vec<_>>());
        assert_eq!(rendered.matches("::gamma_rt::f(").count(), 128);
        syn::parse_file(&rendered).expect("all function markers preserve syntax");
    }
}
