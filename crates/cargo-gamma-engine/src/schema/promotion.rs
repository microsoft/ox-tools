// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::fmt::Write as _;
use core::ops::Range;

use super::{AssignedMutant, Node, build_tree, copy};

pub(super) struct Promotion {
    name: String,
    selector: String,
    pub(super) definition: String,
}

impl Promotion {
    pub(super) fn new(text: &str, span: &Range<usize>, sites: &[&AssignedMutant<'_>], prefix: &str) -> Self {
        // #[gamma::skip(relational.lt_to_le, tag = "equivalent", reason = "The only expression starting at the returned borrow's start is the whole borrow, which the final filter excludes.")]
        let start = sites.partition_point(|site| site.span.start < span.start);
        let sites = sites[start..]
            .iter()
            // #[gamma::skip(relational.lt_to_le, tag = "equivalent", reason = "Sites are nonempty, so a site starting at span.end also ends after it and fails the final containment filter.")]
            .take_while(|site| site.span.start < span.end)
            .filter(|site| site.span.end <= span.end && *site.span != *span)
            .copied()
            .collect::<Vec<_>>();
        let roots = build_tree(&sites).expect("a subset of the already validated mutation forest cannot introduce partial overlaps");
        let name = format!("{prefix}_{}", span.start);
        let selector = format!("{prefix}_select");
        let mut definition = format!("macro_rules! {name} {{ ($select:ident) => {{ ");
        template(text, span.clone(), &roots, &mut definition);
        definition.push_str(" }; } ");
        Self {
            name,
            selector,
            definition,
        }
    }

    pub(super) fn replacement(&self, span: &Range<usize>, replacement: &str) -> String {
        let Self { name, selector, .. } = self;
        let (start, end) = (span.start, span.end);
        format!(
            "{{ macro_rules! {selector} {{ \
             (({start}, {end}), $_original:expr) => {{ ({replacement}) }}; \
             ($_site:tt, $original:expr) => {{ $original }}; \
             }} {name}!({selector}) }}"
        )
    }
}

pub(super) fn fresh_prefix(text: &str) -> String {
    // #[gamma::skip(literal.int_increment, literal.int_to_one, tag = "equivalent", reason = "Starting at one instead of zero still returns an unused numbered macro prefix; the particular unused suffix has no semantic effect.")]
    let mut suffix = 0_usize;
    while text.contains(&format!("__gamma_promoted{suffix}_")) {
        // #[gamma::skip(stmt.delete_assign, literal.int_decrement, literal.int_to_zero, tag = "timeout", reason = "Deleting the increment or reducing its step to zero never advances past a colliding prefix.")]
        suffix += 1;
    }
    format!("__gamma_promoted{suffix}")
}

fn template(text: &str, span: Range<usize>, children: &[Node<'_>], out: &mut String) {
    let mut cursor = span.start;
    for child in children {
        out.push_str(copy(text, cursor..child.span.start));
        let _ = write!(out, "$select!(({}, {}), ", child.span.start, child.span.end);
        template(text, child.span.clone(), &child.children, out);
        out.push(')');
        cursor = child.span.end;
    }
    out.push_str(copy(text, cursor..span.end));
}
