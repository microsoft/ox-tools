// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::fmt::Write as _;
use core::ops::Range;

use crate::schema::{AssignedMutant, Node, build_tree, copy};

/// One shared aggregate template per returned borrow, with one local selector per replacement.
///
/// Selectors match original spans. Guards stay outside the borrow to retain constant promotion.
pub(super) struct Promotion {
    name: String,
    selector: String,
    pub(super) definition: String,
}

impl Promotion {
    /// `sites` is the validated original mutation forest, ordered by ascending start,
    /// then descending end and ascending ordinal, as supplied to `build_tree`.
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
    let occurrences = text
        .match_indices(
            // #[gamma::skip(literal.str_to_empty, tag = "performance-only", reason = "Counting empty-string matches only increases the search bound. The unchanged collision predicate still selects the same first unused prefix, guaranteed within the original bound.")]
            "__gamma_promoted",
        )
        .count();
    // Both template and selector names append `_` to this numbered stem.
    let suffix = (0..=occurrences)
        .find(|suffix| !text.contains(&format!("__gamma_promoted{suffix}_")))
        .expect("there are more candidate prefixes than occurrences of their shared stem in the source");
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

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::fresh_prefix;

    #[test]
    fn fresh_prefix_skips_colliding_templates_and_selectors() {
        for (text, expected) in [
            ("", "__gamma_promoted0"),
            ("__gamma_promoted0_select __gamma_promoted1_123", "__gamma_promoted2"),
            ("__gamma_promoted0_123 __gamma_promoted2_select", "__gamma_promoted1"),
        ] {
            assert_eq!(fresh_prefix(text), expected, "{text}");
        }
    }
}
