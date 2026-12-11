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
        let previous = self.opaque;
        self.opaque |= !transparent(&i.attrs);
        visit::visit_file(self, i);
        self.opaque = previous;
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
            active.retain(|&owner| functions.bodies[owner].0.end > span.start);
            active.push(index);
        }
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
            let Some((span, id)) = functions.next() else { break };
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
            let Some(node) = originals.next() else { break };
            node
        };
        while stack.last().is_some_and(|parent| node.span.start >= parent.span.end) {
            let Some(finished) = stack.pop() else { break };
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
    fn function_groups_keep_nested_functions_separate_and_record_before_body_replacements() {
        let text = "fn outer(flag: bool) -> i32 { fn inner() -> i32 { 42 } if flag { inner() } else { 7 } }";
        let outer = text.find('{').unwrap()..text.len();
        let inner = text.find("42").unwrap()..text.find("42").unwrap() + 2;
        let branch = text.rfind('7').unwrap()..text.rfind('7').unwrap() + 1;
        let sites = [
            AssignedMutant::from_parts(Ordinal::new(8), &outer, "0", Shape::Block),
            AssignedMutant::from_parts(Ordinal::new(3), &inner, "0", Shape::Expr),
            AssignedMutant::from_parts(Ordinal::new(11), &branch, "0", Shape::Expr),
        ];
        let (rendered, guards, groups) = instrument_with_function_guards(text, &sites).unwrap();
        assert_eq!(groups, HashMap::from_iter([(8, 8), (3, 3), (11, 8)]));
        assert_eq!(guards.len(), 3);
        assert!(rendered.find("::gamma_rt::f(8u32)").unwrap() < rendered.find("::gamma_rt::a(8u32)").unwrap());
        assert_eq!(rendered.matches("::gamma_rt::f(").count(), 2);
        syn::parse_file(&rendered).expect("entry markers preserve function-body syntax");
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
