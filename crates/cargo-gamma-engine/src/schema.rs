// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Encoding a whole population of mutants into a single compilable source tree.
//!
//! This is the idea the tool is built on. The conventional way to test a mutant is to edit the
//! source, compile, run the suite, and revert — which means one full build per mutant, and a build
//! is far and away the most expensive thing in the loop. Instead, every mutant is compiled into
//! the tree *at once*, each one behind a runtime guard, and a single environment variable picks
//! which one is live. The build happens once; testing a mutant costs a process launch.
//!
//! The construction that makes this possible is called a *mutant schema*, after Untch, Offutt and
//! Harrold, who introduced it in 1993 for Fortran. A guarded site looks like this:
//!
//! ```text
//! original:     a < b
//! instrumented: (if ::gamma_rt::a(7u32) { (a) <= (b) } else { a < b })
//! ```
//!
//! # Why only the default branch carries nested guards
//!
//! A mutation site can contain others: in `a + b < c` the `<` site contains the `+` site. The
//! obvious encoding instruments both arms of every guard, which makes the output grow as
//! `2^depth` and duplicates whole subtrees.
//!
//! It is also unnecessary. Exactly one mutant is active in a process, so if the `<` mutant is
//! live then no `+` mutant can be, and the `<` arm can hold the plain original text of its
//! operands. Only the `else` arm — the one taken when this site is not the active mutant — needs
//! instrumented children. That makes the encoding linear in the size of the source.
//!
//! The alternative, binding operands to temporaries and sharing them between arms, was rejected:
//! it would defeat the short-circuit of `&&` and `||`, move values that were only borrowed, and
//! change when temporaries are dropped. Duplicating the operand text costs compile time; changing
//! any of those three would change what the tests prove.

use core::fmt::Write as _;
use core::num::{NonZeroU8, NonZeroU32};
use core::ops::Range;
use std::collections::hash_map::Entry;

use syn::spanned::Spanned as _;
use syn::visit::{self, Visit};

use crate::error::Error;
#[cfg(test)]
use crate::model::MutantDefinition;
use crate::ops::collect::Shape;
use crate::schema::promotion::Promotion;
use crate::{HashMap, Result};

/// The crate path of the guard predicate, as it appears in instrumented source.
pub const GUARD_PATH: &str = "::gamma_rt::a";

/// The crate path of the two-variant iterator wrapper, as it appears in instrumented source.
///
/// Used by iterator-valued block and expression shapes whose two arms cannot be made to agree on a
/// type without it.
pub const EITHER_PATH: &str = "::gamma_rt::Either";

/// A one-based line and column in instrumented text, ordered as the text reads.
///
/// The coordinates are private because zero is not a position. Everything that consumes one — a
/// compiler diagnostic, an editor, the diagnostic-attribution logic that decides which mutant a
/// build error belongs to — counts from one, so a zero would compare as strictly before the first
/// character of the file and silently widen every containment test that reaches it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position {
    line: NonZeroU32,
    column: NonZeroU32,
}

impl Position {
    /// Builds a position from one-based coordinates, rejecting a zero in either.
    ///
    /// Returns `None` rather than clamping, because the callers that reach this hold numbers
    /// copied out of someone else's JSON: a zero there means the producer did not mean a position
    /// at all, and turning it into line one would attribute a diagnostic to real code.
    #[must_use]
    pub const fn new(line: u32, column: u32) -> Option<Self> {
        match (NonZeroU32::new(line), NonZeroU32::new(column)) {
            (Some(line), Some(column)) => Some(Self { line, column }),
            _other => None,
        }
    }

    /// Builds a position from zero-based coordinates, as an offset sweep counts them.
    ///
    /// Total by construction: adding one to a count that starts at zero cannot produce zero, and a
    /// count too large for `u32` saturates to the largest representable position rather than
    /// wrapping into a small one.
    #[must_use]
    pub(crate) fn from_zero_based(line: usize, column: usize) -> Self {
        let one_based = |count: usize| {
            u32::try_from(count)
                .ok()
                .and_then(|count| count.checked_add(1))
                .and_then(NonZeroU32::new)
                .unwrap_or(NonZeroU32::MAX)
        };

        Self {
            line: one_based(line),
            column: one_based(column),
        }
    }

    /// The one-based line.
    #[inline]
    #[must_use]
    pub const fn line(self) -> u32 {
        self.line.get()
    }

    /// The one-based column.
    #[inline]
    #[must_use]
    pub const fn column(self) -> u32 {
        self.column.get()
    }
}

/// Where one mutant's guard landed in instrumented text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Guard {
    /// The whole guarded site: the `if`, the mutated branch, and the original text.
    pub site: Range<Position>,

    /// Just the mutated branch — the only text in the tree that is not a copy of the original.
    ///
    /// Nested guards go exclusively in the `else` branch, so these ranges never overlap between
    /// mutants, not even for two mutants of the same site. A compiler diagnostic landing inside
    /// one identifies that replacement, but an inference consequence need not identify its cause.
    /// A deletion mutant has no replacement text at all, and so has nothing here.
    pub mutated: Option<Range<Position>>,
}

/// Which guard, of all the guards in one instrumented tree, a mutant is selected by.
///
/// A newtype because the number is one of several `u32` counts that travel together and mean
/// entirely different things: an occurrence counts repeats of a site within an item, a replacement
/// index counts a mutator's alternatives for one site, and this counts mutants across the whole
/// run. They are interchangeable to the compiler and to the eye, and swapping two of them produces
/// a tree that builds, runs, and attributes every verdict to the wrong mutant.
///
/// Zero is not a guard. A mutant an earlier run already settled, or that a shard left out, keeps
/// zero because it was never scheduled, and nothing in the tree ever tests for it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ordinal(u32);

impl Ordinal {
    /// Names the guard this ordinal selects.
    #[must_use]
    pub const fn new(ordinal: u32) -> Self {
        Self(ordinal)
    }

    /// The number as the instrumented tree spells it.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

/// A source-level mutant definition paired with the run-local ordinal that selects its guard.
#[derive(Clone, Copy, Debug)]
pub struct AssignedMutant<'a> {
    ordinal: Ordinal,
    span: &'a Range<usize>,
    replacement: &'a str,
    shape: Shape,
}

impl<'a> AssignedMutant<'a> {
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new(ordinal: Ordinal, definition: &'a MutantDefinition) -> Self {
        Self::from_parts(ordinal, definition.span(), &definition.replacement, definition.shape)
    }

    #[doc(hidden)]
    #[must_use]
    pub const fn from_parts(ordinal: Ordinal, span: &'a Range<usize>, replacement: &'a str, shape: Shape) -> Self {
        Self {
            ordinal,
            span,
            replacement,
            shape,
        }
    }
}

/// Which of a guard's up to four positions one resolved offset belongs to.
#[derive(Clone, Copy)]
enum Slot {
    SiteStart,
    SiteEnd,
    MutatedStart,
    MutatedEnd,
}

/// A guard's positions as they are filled in during the sweep in [`positions`], before every field
/// that the mutant's shape requires is known to be present.
#[derive(Clone, Copy, Default)]
struct Slots {
    site_start: Option<Position>,
    site_end: Option<Position>,
    mutated_start: Option<Position>,
    mutated_end: Option<Position>,
}

/// Maps each mutant ordinal to where its guard landed in the instrumented text.
///
/// A guard emits both the mutated text and the original, so a multi-line site grows and every
/// later line shifts. Instrumented text therefore does not line up with its source, and anything
/// attributing a compiler diagnostic to a mutant has to use these positions rather than the
/// mutant's source line.
///
/// Every guard needs up to four offsets resolved (`site.start`, `site.end`, and, unless the mutant
/// is a deletion, `mutated.start`/`mutated.end`), and a naive resolver recounts characters from the
/// start of the enclosing line for each one independently — worst case, work proportional to
/// mutant count times line length on a single generated long line. Resolving every offset from
/// every guard in one ascending sweep instead makes the total character-counting work proportional
/// to the text once, with the sweep never re-reading a byte it has already counted.
fn positions(text: &str, spans: &HashMap<u32, (Range<usize>, Range<usize>)>) -> HashMap<u32, Guard> {
    // #[gamma::skip(all, tag = "equivalent", reason = "Only the line-index vector's initial capacity changes; the same newline offsets are appended independently of capacity.")]
    let mut starts: Vec<usize> = Vec::with_capacity(text.len() / 32);

    // The first-line sweep already starts at byte zero; this entry supplies the line-number slot,
    // while its byte value is never used to reset the cursor.
    // #[gamma::skip(literal.int_increment, reason = "changing the unused first-line start leaves every resolved position unchanged")]
    starts.push(0);
    starts.extend(text.match_indices('\n').map(|(at, _matched)| at + 1));

    // #[gamma::skip(all, tag = "equivalent", reason = "Only the slot-request vector's initial capacity changes; its appended entries and sort order are independent of capacity.")]
    let mut requests: Vec<(usize, u32, Slot)> = Vec::with_capacity(spans.len() * 4);

    for (ordinal, (site, mutated)) in spans {
        requests.push((site.start, *ordinal, Slot::SiteStart));
        requests.push((site.end, *ordinal, Slot::SiteEnd));

        if !mutated.is_empty() {
            requests.push((mutated.start, *ordinal, Slot::MutatedStart));
            requests.push((mutated.end, *ordinal, Slot::MutatedEnd));
        }
    }

    // Ascending order lets the sweep below only ever move forward: to a later line, or to a later
    // byte within the line it is already on.
    requests.sort_by_key(|(offset, ..)| *offset);

    let mut resolved: HashMap<u32, Slots> = HashMap::default();
    let mut line = 0_usize;
    let mut cursor = 0_usize;
    let mut column = 0_usize;

    for (offset, ordinal, slot) in requests {
        let containing_line = starts.partition_point(|start| *start <= offset).saturating_sub(1);

        // #[gamma::skip(cond.always_true, relational.gt_to_ge, reason = "resetting to the same line start recomputes the identical character column instead of extending the already-counted prefix")]
        if containing_line > line {
            line = containing_line;
            cursor = starts[line];
            column = 0;
        }

        // `offset` never precedes `cursor`: requests are sorted ascending, so each one is no
        // earlier than the last, and the line advance above only ever resets the cursor to a line
        // start no later than the offset that triggered it. Both are byte offsets into valid UTF-8
        // spans built by `render`, so both land on character boundaries.
        let prefix = text
            .get(cursor..offset)
            .expect("cursor never exceeds offset and both are char-boundary offsets into this text");

        column += prefix.chars().count();
        cursor = offset;

        let position = Position::from_zero_based(line, column);

        let slots = resolved.entry(ordinal).or_default();

        match slot {
            Slot::SiteStart => slots.site_start = Some(position),
            Slot::SiteEnd => slots.site_end = Some(position),
            Slot::MutatedStart => slots.mutated_start = Some(position),
            Slot::MutatedEnd => slots.mutated_end = Some(position),
        }
    }

    spans
        .keys()
        .map(|ordinal| {
            let slots = resolved.remove(ordinal).unwrap_or_default();

            let guard = Guard {
                site: slots.site_start.expect("every span above requests its own site.start")
                    ..slots.site_end.expect("every span above requests its own site.end"),
                mutated: slots.mutated_start.zip(slots.mutated_end).map(|(start, end)| start..end),
            };

            (*ordinal, guard)
        })
        .collect()
}

/// A node in the containment tree of mutation sites within one file.
#[derive(Debug)]
struct Node<'a> {
    span: Range<usize>,
    shape: Shape,
    function: Option<u32>,

    /// Every mutant sharing exactly this span, in ordinal order.
    mutants: Vec<(u32, &'a str)>,

    /// Sites strictly contained within this one.
    children: Vec<Self>,
}

/// Rewrites one file so that it encodes every one of the given mutants.
///
/// Any mutant whose span is not a region of `text` that can be replaced is skipped rather than
/// spliced at a wrong offset, because a bad offset would silently corrupt unrelated code and the
/// resulting failures would be blamed on the test suite. A valid span is nonempty, in bounds, and
/// starts and ends on UTF-8 character boundaries.
///
/// # Errors
///
/// Returns an error if two mutants have spans that overlap without nesting, which would make the
/// rewrite ambiguous.
pub fn instrument(text: &str, mutants: &[AssignedMutant<'_>]) -> Result<String> {
    instrument_with_guards(text, mutants).map(|(out, _guards)| out)
}

/// Rewrites one file as [`instrument`] does, also reporting where each guard landed.
///
/// The positions are one-based and refer to the returned text, not to `text`.
///
/// # Errors
///
/// Returns an error if two mutants have spans that overlap without nesting.
pub fn instrument_with_guards(text: &str, mutants: &[AssignedMutant<'_>]) -> Result<(String, HashMap<u32, Guard>)> {
    instrument_schema(text, mutants, false).map(|(text, guards, _functions)| (text, guards))
}

/// Rewrites a campaign schema with function entry markers and run-local group membership.
///
/// Unsupported functions retain their mutation guards without a coverage group.
///
/// # Errors
///
/// Returns an error if mutation spans overlap without nesting.
#[expect(
    clippy::type_complexity,
    reason = "text, diagnostic guards, and function membership describe one rendered schema"
)]
pub fn instrument_with_function_guards(
    text: &str,
    mutants: &[AssignedMutant<'_>],
) -> Result<(String, HashMap<u32, Guard>, HashMap<u32, u32>)> {
    instrument_schema(text, mutants, true)
}

#[expect(clippy::type_complexity, reason = "shared rendering retains the existing guard-only API")]
fn instrument_schema(
    text: &str,
    mutants: &[AssignedMutant<'_>],
    record_functions: bool,
) -> Result<(String, HashMap<u32, Guard>, HashMap<u32, u32>)> {
    let mut sites: Vec<&AssignedMutant<'_>> = mutants.iter().filter(|mutant| spliceable(text, mutant.span)).collect();

    // Outermost first, and within one span the lowest ordinal first, so that the tree builds by a
    // single stack walk and guard order is deterministic.
    sites.sort_by(|left, right| {
        left.span
            .start
            .cmp(&right.span.start)
            .then_with(|| right.span.end.cmp(&left.span.end))
            .then_with(|| left.ordinal.cmp(&right.ordinal))
    });

    let original_roots = build_tree(&sites)?;
    let syntax = syntax::Syntax::of(text);
    let mut prefix = None;
    let mut promotions = HashMap::default();
    let lifted = sites
        .iter()
        .map(|site| {
            let borrow = (site.shape == Shape::Expr)
                .then(|| syntax.returned_borrow(site.span))
                .flatten()
                .filter(|borrow| **borrow != *site.span)?;
            let promotion = match promotions.entry(borrow) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => entry.insert(Promotion::new(
                    text,
                    borrow,
                    &sites,
                    prefix.get_or_insert_with(|| promotion::fresh_prefix(text)),
                )),
            };
            Some((borrow, promotion.replacement(site.span, site.replacement)))
        })
        .collect::<Vec<_>>();
    let relocated = sites
        .iter()
        .zip(&lifted)
        .map(|(site, lifted)| {
            lifted.as_ref().map_or(**site, |(span, replacement)| {
                AssignedMutant::from_parts(site.ordinal, span, replacement, Shape::Expr)
            })
        })
        .collect::<Vec<_>>();
    // #[gamma::skip(cond.always_true, tag = "equivalent", reason = "Without lifted sites, relocated contains identical sites and the repeated sort and tree construction produce original_roots unchanged.")]
    let mut roots = if lifted.iter().any(Option::is_some) {
        let mut sites = relocated.iter().collect::<Vec<_>>();
        sites.sort_by(|left, right| {
            left.span
                .start
                .cmp(&right.span.start)
                .then_with(|| right.span.end.cmp(&left.span.end))
                .then_with(|| left.ordinal.cmp(&right.ordinal))
        });
        build_tree(&sites)?
    } else {
        original_roots
    };
    let functions = if record_functions {
        functions::group(text, &sites, &mut roots)
    } else {
        HashMap::default()
    };
    let text = syntax.without_forced_inlining(&sites);
    // #[gamma::skip(all, tag = "equivalent", reason = "Only the output buffer's initial capacity changes; every emitted byte is appended independently of capacity.")]
    let mut out = String::with_capacity(text.len() + text.len() / 4);
    let mut spans = HashMap::default();
    let mut cursor = 0;

    for root in &roots {
        out.push_str(copy(&text, cursor..root.span.start));
        render(&text, root, &mut out, &mut spans, None, &syntax, &promotions);
        cursor = root.span.end;
    }

    out.push_str(copy(&text, cursor..text.len()));

    let guards = positions(&out, &spans);

    Ok((out, guards, functions))
}

/// Whether a span names a region of `text` that can be replaced.
///
/// Length is not the whole of it. A span whose endpoint falls inside a character is within the
/// text and still cannot be sliced, and the failure that follows is the worst of the three
/// available: not an error, not a splice at a wrong offset, but the silent disappearance of every
/// region the bad endpoint bounds. Nothing downstream can catch that — the guard the mutant asked
/// for is emitted correctly, so the invariant check over the guards passes, and only the code
/// around them is gone.
///
/// Within one parse this cannot happen, because every span is a token span and token spans fall on
/// character boundaries. The spans and the text come from two independent reads of the file, so
/// "within one parse" is an assumption rather than a fact.
const fn spliceable(text: &str, span: &Range<usize>) -> bool {
    span.start < span.end && span.end <= text.len() && text.is_char_boundary(span.start) && text.is_char_boundary(span.end)
}

/// The text a range covers, for a range built from endpoints that have already been vetted.
///
/// Every caller composes its range from the endpoints of spans that passed [`spliceable`], in an
/// order the containment tree fixes: a parent's start precedes its first child's, siblings do not
/// overlap, and each range ends no later than the enclosing node. So the slice exists, and saying
/// so out loud is the point — the alternative spelling substitutes an empty string for a range
/// that does not, which is how a region of the file goes missing without anyone being told.
fn copy(text: &str, range: Range<usize>) -> &str {
    text.get(range)
        .expect("every range here is built from vetted endpoints in containment order")
}

/// Groups sites into a forest ordered by containment.
fn build_tree<'a>(sites: &[&'a AssignedMutant<'a>]) -> Result<Vec<Node<'a>>> {
    // Neither can ever hold more than one node per site: `roots` gains at most one entry per site
    // that closes out to the top level, and `stack` holds at most one open node per site.
    let mut roots: Vec<Node<'a>> = Vec::with_capacity(sites.len());
    let mut stack: Vec<Node<'a>> = Vec::with_capacity(sites.len());

    for mutant in sites {
        // Close every open node this site is not inside.
        while let Some(top) = stack.last() {
            // #[gamma::skip(loop.break_to_continue, reason = "continuing after finding the containing node repeatedly inspects that same node forever")]
            if mutant.span.start < top.span.end {
                break;
            }

            // #[gamma::skip(loop.break_to_continue, reason = "the while condition observed a nonempty stack and no intervening operation changes it, so pop cannot enter this else branch")]
            let Some(finished) = stack.pop() else { break };

            attach(finished, &mut stack, &mut roots);
        }

        if let Some(top) = stack.last_mut() {
            // Two mutants share a node only when they mutate the same text in the same way. Equal
            // spans with different shapes would be spliced with the wrong wrapper — an expression
            // guard around a statement, say — so they are kept apart and nested instead.
            if top.span == *mutant.span && top.shape == mutant.shape {
                top.mutants.push((mutant.ordinal.get(), mutant.replacement));
                continue;
            }

            // Partial overlap. A single parse cannot produce this, so it means spans from two
            // different parses were mixed, and splicing either one would corrupt the other.
            if mutant.span.end > top.span.end {
                return Err(Error::new(format!(
                    "mutation sites {:?} and {:?} overlap without nesting",
                    top.span, mutant.span
                )));
            }
        }

        stack.push(Node {
            span: (*mutant.span).clone(),
            shape: mutant.shape,
            function: None,
            mutants: vec![(mutant.ordinal.get(), mutant.replacement)],
            children: Vec::new(),
        });
    }

    while let Some(finished) = stack.pop() {
        attach(finished, &mut stack, &mut roots);
    }

    // #[gamma::skip(iter.remove_sort, reason = "instrument_with_guards passes sites sorted by start, and stack closures attach roots in that same increasing order")]
    roots.sort_by_key(|node| node.span.start);

    Ok(roots)
}

/// Files a finished node under its parent, or under the roots when it has none.
fn attach<'a>(node: Node<'a>, stack: &mut [Node<'a>], roots: &mut Vec<Node<'a>>) {
    if let Some(parent) = stack.last_mut() {
        parent.children.push(node);
    } else {
        roots.push(node);
    }
}

#[cfg(test)]
fn block_leading_expression(source: &str) -> bool {
    syn::parse_str::<syn::Expr>(source.trim_start()).is_ok_and(|expression| syntax::block_leading(&expression))
}

/// Writes the instrumented form of one node, recording the output each guard covers.
fn render(
    text: &str,
    node: &Node<'_>,
    out: &mut String,
    spans: &mut HashMap<u32, (Range<usize>, Range<usize>)>,
    returns: Option<&Returns>,
    syntax: &syntax::Syntax<'_>,
    promotions: &HashMap<&Range<usize>, Promotion>,
) {
    if let Some(function) = node.function {
        let _ = write!(out, "{{ ::gamma_rt::f({function}u32); ");
    }
    let promotion = promotions.get(&node.span);
    if let Some(promotion) = promotion {
        out.push_str("({ ");
        out.push_str(&promotion.definition);
    }
    let own_returns = iterator_returns(node, syntax);
    let returns = own_returns.as_ref().or(returns);
    let group_original = node.shape == Shape::Expr && syntax.block_leading(&node.span);
    let start = out.len();
    let mut mutated = Vec::with_capacity(node.mutants.len());

    for (ordinal, replacement) in &node.mutants {
        match node.shape {
            Shape::Expr | Shape::Block | Shape::IterBlock | Shape::IterExpr | Shape::IterWrappedBlock { .. } => {
                let opening = if matches!(node.shape, Shape::Expr | Shape::IterExpr) {
                    "("
                } else {
                    "{ "
                };

                let _ = write!(out, "{opening}if {GUARD_PATH}({ordinal}u32) {{ ");

                // The mutant is the left variant and the original the right, which is what makes
                // the two arms one type. See `Shape::IterBlock`.
                if matches!(node.shape, Shape::IterBlock | Shape::IterExpr) {
                    let _ = write!(out, "{EITHER_PATH}::L(");
                } else if matches!(node.shape, Shape::IterWrappedBlock { .. }) {
                    out.push('(');
                }

                let from = out.len();

                render_replacement(replacement, node, own_returns.as_ref(), returns, out);
                mutated.push((*ordinal, from..out.len()));

                if matches!(node.shape, Shape::IterBlock | Shape::IterExpr) {
                    out.push(')');
                } else if let Shape::IterWrappedBlock { depth } = node.shape {
                    out.push(')');
                    iterator_maps(out, depth, "L");
                }

                out.push_str(" } else { ");

                // Every `else` arm is wrapped, not just the one holding the original text. An
                // outer arm holds the next guard down, whose type is an `Either` of its own, and
                // the two arms only agree once that is the right-hand side of this one.
                if matches!(node.shape, Shape::IterBlock | Shape::IterExpr) {
                    let _ = write!(out, "{EITHER_PATH}::R(");
                } else if matches!(node.shape, Shape::IterWrappedBlock { .. }) {
                    out.push('(');
                }
            }
            Shape::Continue | Shape::Break => {
                let _ = write!(out, "{{ if {GUARD_PATH}({ordinal}u32) {{ ");
                let from = out.len();

                out.push_str(replacement);
                mutated.push((*ordinal, from..out.len()));
                out.push_str("; } ");
            }
            Shape::Stmt => {
                let _ = write!(out, "if !{GUARD_PATH}({ordinal}u32) {{ ");
                mutated.push((*ordinal, out.len()..out.len()));
            }
            // Written after the pattern rather than before it, so nothing is emitted here.
            Shape::Arm => {}
        }
    }

    // The innermost thing is the original text with this node's children instrumented in place.
    if let Some(returns) = &own_returns {
        let _ = write!(out, "'{}: {{ ", returns.label);
    }
    if group_original {
        out.push('(');
    }
    let mut cursor = node.span.start;

    for child in &node.children {
        write_return_text(text, cursor..child.span.start, out, returns.map(Returns::view));
        render(text, child, out, spans, returns, syntax, promotions);
        cursor = child.span.end;
    }

    write_return_text(text, cursor..node.span.end, out, returns.map(Returns::view));
    if own_returns.is_some() {
        out.push_str(" }");
    }
    if group_original {
        out.push(')');
    }

    // An arm is disabled by a guard trailing its pattern. Several mutants on one arm chain with
    // `&&`, which is correct however many there are, though only one can ever be active at once.
    if node.shape == Shape::Arm {
        for (index, (ordinal, _replacement)) in node.mutants.iter().enumerate() {
            let joiner = if index == 0 { " if" } else { " &&" };

            let _ = write!(out, "{joiner} !{GUARD_PATH}({ordinal}u32)");
            mutated.push((*ordinal, out.len()..out.len()));
        }
    }

    close_guards(node, out);

    let end = out.len();

    for (ordinal, region) in mutated {
        let _ = spans.insert(ordinal, (start..end, region));
    }
    if promotion.is_some() {
        out.push_str(" })");
    }
    if node.function.is_some() {
        out.push_str(" }");
    }
}

fn close_guards(node: &Node<'_>, out: &mut String) {
    let wrapped_close;
    let close = match node.shape {
        Shape::Expr => " })",
        Shape::Block => " } }",
        Shape::IterExpr => ") })",
        // The extra `)` closes the `Either::R` this arm was opened with.
        Shape::IterBlock => ") } }",
        Shape::IterWrappedBlock { depth } => {
            let mut closing = String::from(")");
            iterator_maps(&mut closing, depth, "R");
            closing.push_str(" } }");
            wrapped_close = closing;
            &wrapped_close
        }
        Shape::Continue | Shape::Break | Shape::Stmt => " }",
        // The guard is the whole of the change, and it is already written.
        Shape::Arm => "",
    };

    for _ in 0..node.mutants.len() {
        out.push_str(close);
    }
}

fn iterator_maps(out: &mut String, depth: NonZeroU8, variant: &str) {
    for _ in 1..depth.get() {
        out.push_str(".map(|__gamma_value| __gamma_value");
    }
    let _ = write!(out, ".map({EITHER_PATH}::{variant})");
    for _ in 1..depth.get() {
        out.push(')');
    }
}

fn render_replacement(replacement: &str, node: &Node<'_>, own: Option<&Returns>, inherited: Option<&Returns>, out: &mut String) {
    // Non-iterator children can inherit a return context when their original span fully contains
    // one of its return sites. Other replacements need no return parsing.
    let context = own.or_else(|| {
        inherited.filter(|returns| {
            returns
                .sites
                .iter()
                .any(|site| site.start >= node.span.start && site.end <= node.span.end)
        })
    });
    let Some(context) = context else {
        out.push_str(replacement);
        return;
    };
    let sites = return_sites(replacement);
    if sites.is_empty() {
        out.push_str(replacement);
        return;
    }
    if own.is_some() {
        let _ = write!(out, "'{}: {{ ", context.label);
    }
    // Replacement sites are relative to this replacement, not the original source.
    let returns = ReturnView {
        label: &context.label,
        sites: &sites,
    };
    write_return_text(replacement, 0..replacement.len(), out, Some(returns));
    if own.is_some() {
        out.push_str(" }");
    }
}

struct Returns {
    label: String,
    sites: Vec<Range<usize>>,
}

impl Returns {
    fn view(&self) -> ReturnView<'_> {
        ReturnView {
            label: &self.label,
            sites: &self.sites,
        }
    }
}

struct ReturnView<'a> {
    label: &'a str,
    sites: &'a [Range<usize>],
}

fn iterator_returns(node: &Node<'_>, syntax: &syntax::Syntax<'_>) -> Option<Returns> {
    if !matches!(node.shape, Shape::IterBlock | Shape::IterWrappedBlock { .. }) {
        return None;
    }
    let sites = syntax.returns(&node.span);
    (!sites.is_empty()).then(|| Returns {
        label: format!("__gamma_return_{}", node.mutants[0].0),
        sites,
    })
}

// Iterator guards map their completed value into Either. Early exits must finish that same
// mapping, while returns belonging to nested functions, closures, and async blocks stay untouched.
fn return_sites(source: &str) -> Vec<Range<usize>> {
    #[derive(Default)]
    struct Walk(Vec<Range<usize>>);
    impl<'ast> Visit<'ast> for Walk {
        fn visit_expr_return(&mut self, i: &'ast syn::ExprReturn) {
            self.0.push(i.return_token.span().byte_range());
            visit::visit_expr_return(self, i);
        }
        fn visit_expr_closure(&mut self, _i: &'ast syn::ExprClosure) {}
        fn visit_expr_async(&mut self, _i: &'ast syn::ExprAsync) {}
        fn visit_item_fn(&mut self, _i: &'ast syn::ItemFn) {}
        fn visit_impl_item_fn(&mut self, _i: &'ast syn::ImplItemFn) {}
        fn visit_trait_item_fn(&mut self, _i: &'ast syn::TraitItemFn) {}
    }
    let Ok(expression) = syn::parse_str::<syn::Expr>(source) else {
        return
        // #[gamma::skip(return_value.default, reason = "The original Vec::new() already constructs the default value of its inferred return type.", tag = "equivalent")]
        Vec::new();
    };
    let mut walk = Walk::default();
    walk.visit_expr(&expression);
    walk.0
}

fn write_return_text(text: &str, range: Range<usize>, out: &mut String, returns: Option<ReturnView<'_>>) {
    let mut cursor = range.start;
    if let Some(returns) = returns {
        for site in returns.sites {
            if site.start >= cursor && site.end <= range.end {
                out.push_str(copy(text, cursor..site.start));
                let _ = write!(out, "break '{}", returns.label);
                cursor = site.end;
            }
        }
    }
    out.push_str(copy(text, cursor..range.end));
}

mod functions;
mod promotion;
mod syntax;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use core::num::NonZeroU8;
    use core::ops::Range;

    use super::{
        AssignedMutant, Guard, Node, Ordinal, Position, Returns, Shape, iterator_returns, render_replacement, return_sites,
        write_return_text,
    };
    use crate::{HashMap, Result};

    #[test]
    fn replacement_return_context_requires_at_least_one_fully_contained_original_site() {
        let node = Node {
            span: 10..20,
            shape: Shape::Expr,
            function: None,
            mutants: vec![(1, "unused")],
            children: Vec::new(),
        };
        for (sites, expected) in [
            (vec![], "return 1"),
            (core::iter::once(0..6).collect(), "return 1"),
            (core::iter::once(20..26).collect(), "return 1"),
            (core::iter::once(5..25).collect(), "return 1"),
            (core::iter::once(10..16).collect(), "break 'context 1"),
            (core::iter::once(14..20).collect(), "break 'context 1"),
            (vec![0..6, 10..16], "break 'context 1"),
        ] {
            let inherited = Returns {
                label: "context".into(),
                sites,
            };
            let mut actual = String::new();
            render_replacement("return 1", &node, None, Some(&inherited), &mut actual);
            assert_eq!(actual, expected);
        }
        let own = Returns {
            label: "owned".into(),
            sites: core::iter::once(10..16).collect(),
        };
        let mut actual = String::new();
        render_replacement("return 1", &node, Some(&own), None, &mut actual);
        assert_eq!(actual, "'owned: { break 'owned 1 }");
        actual.clear();
        render_replacement("1", &node, Some(&own), None, &mut actual);
        assert_eq!(actual, "1");
    }

    #[test]
    fn nested_return_sites_are_all_shifted_to_absolute_iterator_block_offsets() {
        let text = "fn f() { return return 1; }";
        let mut node = Node {
            span: 7..text.len(),
            shape: Shape::IterBlock,
            function: None,
            mutants: vec![(19, "unused")],
            children: Vec::new(),
        };
        let syntax = super::syntax::Syntax::of(text);
        let actual = iterator_returns(&node, &syntax).unwrap();
        assert_eq!(actual.label, "__gamma_return_19");
        assert_eq!(actual.sites, [9..15, 16..22]);
        assert_eq!(return_sites("{ return return 1; }"), [2..8, 9..15]);
        node.shape = Shape::Expr;
        assert!(iterator_returns(&node, &syntax).is_none());
    }

    #[test]
    fn return_text_rewriting_accepts_an_exact_end_boundary_and_skips_sites_outside_the_copy() {
        let returns = Returns {
            label: "target".into(),
            sites: vec![0..6, 7..13],
        };
        let mut actual = String::new();
        write_return_text("return return", 7..13, &mut actual, Some(returns.view()));
        assert_eq!(actual, "break 'target");
        actual.clear();
        write_return_text("return return", 0..6, &mut actual, Some(returns.view()));
        assert_eq!(actual, "break 'target");
        actual.clear();
        write_return_text("return return", 0..5, &mut actual, Some(returns.view()));
        assert_eq!(actual, "retur");
        actual.clear();
        write_return_text("return return", 7..13, &mut actual, None);
        assert_eq!(actual, "return");
    }

    #[test]
    fn nested_wrapped_iterator_returns_leave_inner_function_boundaries_intact() {
        let text = "{ let closure = || { return 9; }; let future = async { return 8; }; fn inner() { return; } struct S; impl S { fn f() { return; } } trait T { fn f() { return; } } if true { return Some(Some(1..3)); } Some(Some(3..5)) }";
        let outer = mutant(
            0..text.len(),
            1,
            "{ return Some(Some(5..7)); }",
            Shape::IterWrappedBlock {
                depth: NonZeroU8::new(2).unwrap(),
            },
        );
        let nested_text = "return Some(Some(1..3))";
        let start = text.find(nested_text).unwrap();
        assert_eq!(
            return_sites(text),
            core::iter::once(start..start + "return".len()).collect::<Vec<_>>()
        );
        let child = mutant(start..start + nested_text.len(), 2, "return Some(Some(7..9))", Shape::Expr);
        let output = instrument(text, &[&outer, &child]).unwrap();
        let _parsed: syn::Expr = syn::parse_str(&output).unwrap();
        assert_eq!(output.matches("break '__gamma_return_1").count(), 3);
        assert!(output.contains("|| { return 9; }"));
        assert!(output.contains("async { return 8; }"));
        assert!(output.contains("fn inner() { return; }"));
        assert_eq!(
            output
                .matches(".map(|__gamma_value| __gamma_value.map(::gamma_rt::Either::L))")
                .count(),
            1
        );
        assert_eq!(
            output
                .matches(".map(|__gamma_value| __gamma_value.map(::gamma_rt::Either::R))")
                .count(),
            1
        );
    }

    #[test]
    fn iterator_return_rewriting_handles_return_free_and_invalid_replacements() {
        let text = "{ return 1..3; }";
        for replacement in ["{ 3..5 }", "{ return 3..5; }"] {
            let site = mutant(0..text.len(), 1, replacement, Shape::IterBlock);
            let output = instrument(text, &[&site]).unwrap();
            let _parsed: syn::Expr = syn::parse_str(&output).unwrap();
            assert!(output.contains("::gamma_rt::Either::R('__gamma_return_1: {"));
            assert_eq!(
                output.matches("break '__gamma_return_1").count(),
                usize::from(replacement.contains("return")) + 1
            );
        }
        assert_eq!(return_sites("not valid rust !").len(), 0);
        let text = "{ Some(1..3) }";
        let site = mutant(
            0..text.len(),
            1,
            "{ Some(3..5) }",
            Shape::IterWrappedBlock {
                depth: NonZeroU8::new(1).unwrap(),
            },
        );
        let output = instrument(text, &[&site]).unwrap();
        assert!(!output.contains("__gamma_return"));
        assert!(output.contains(".map(::gamma_rt::Either::L)"));
        assert!(output.contains(".map(::gamma_rt::Either::R)"));
    }

    #[test]
    fn position_sweep_matches_independent_unicode_prefix_counts() {
        let text = "éxy\n😀z\nlast";
        let boundaries = text
            .char_indices()
            .map(|(offset, _)| offset)
            .chain(core::iter::once(text.len()))
            .collect::<Vec<_>>();
        let mut spans = HashMap::default();
        for (index, &offset) in boundaries.iter().enumerate() {
            let _previous = spans.insert(u32::try_from(index).unwrap(), (0..offset, offset..offset));
        }
        let guards = super::positions(text, &spans);
        for (index, &offset) in boundaries.iter().enumerate() {
            let prefix = &text[..offset];
            let line = prefix.bytes().filter(|&byte| byte == b'\n').count() + 1;
            let column = prefix.rsplit('\n').next().unwrap().chars().count() + 1;
            let guard = &guards[&u32::try_from(index).unwrap()];
            assert_eq!(guard.site.start, at(1, 1));
            assert_eq!(guard.site.end, at(u32::try_from(line).unwrap(), u32::try_from(column).unwrap()));
            assert_eq!(guard.mutated, None);
        }
    }

    #[test]
    fn adjacent_sites_and_same_span_different_shapes_keep_separate_guards() {
        let first = mutant(0..1, 1, "x", Shape::Expr);
        let second = mutant(1..2, 2, "y", Shape::Expr);
        let output = instrument("ab", &[&second, &first]).unwrap();
        assert_eq!(
            output,
            "(if ::gamma_rt::a(1u32) { x } else { a })(if ::gamma_rt::a(2u32) { y } else { b })"
        );

        let statement = mutant(0..1, 2, "", Shape::Stmt);
        let (output, guards) = instrument_with_guards("a", &[&statement, &first]).unwrap();
        assert_eq!(output, "(if ::gamma_rt::a(1u32) { x } else { if !::gamma_rt::a(2u32) { a } })");
        assert!(guards[&1].mutated.is_some());
        assert_eq!(guards[&2].mutated, None);
        let arm = mutant(0..1, 3, "", Shape::Arm);
        let (_, guards) = instrument_with_guards("a", &[&arm]).unwrap();
        assert_eq!(guards[&3].mutated, None);
    }

    #[derive(Debug)]
    struct Mutant {
        ordinal: u32,
        span: Range<usize>,
        replacement: String,
        shape: Shape,
    }

    /// The one-based position a test states, which is never zero.
    fn at(line: u32, column: u32) -> Position {
        Position::new(line, column).expect("a position written into a test is one-based by construction")
    }

    fn instrument(text: &str, mutants: &[&Mutant]) -> Result<String> {
        let assigned = assigned_mutants(mutants);

        super::instrument(text, &assigned)
    }

    fn instrument_with_guards(text: &str, mutants: &[&Mutant]) -> Result<(String, HashMap<u32, Guard>)> {
        let assigned = assigned_mutants(mutants);

        super::instrument_with_guards(text, &assigned)
    }

    fn assigned_mutants<'a>(mutants: &[&'a Mutant]) -> Vec<AssignedMutant<'a>> {
        mutants
            .iter()
            .map(|mutant| AssignedMutant::from_parts(Ordinal::new(mutant.ordinal), &mutant.span, &mutant.replacement, mutant.shape))
            .collect()
    }

    #[test]
    fn guarded_functions_do_not_force_inline_their_expanded_bodies() {
        let text = r##"const LABEL: &str = "#[inline(always)]";
macro_rules! sample { () => { #[inline(always)] fn generated() {} } }
#[inline(/* keep */ always)]
fn changed() -> u8 {
    11
}
#[inline(always)]
fn unchanged() -> u8 { 22 }
"##;
        let only = mutant(span_of(text, "11"), 7, "12", Shape::Expr);

        let (out, guards) = instrument_with_guards(text, &[&only]).unwrap();

        assert!(out.starts_with(
            "const LABEL: &str = \"#[inline(always)]\";\nmacro_rules! sample { () => { #[inline(always)] fn generated() {} } }\n"
        ));
        assert!(out.contains("#[inline(/* keep */ never )]\nfn changed()"));
        assert!(out.contains("(if ::gamma_rt::a(7u32) { 12 } else { 11 })"));
        assert!(out.contains("#[inline(always)]\nfn unchanged() -> u8 { 22 }"));
        assert_eq!(guards[&7].site.start, at(5, 5));
        parse_file(&out).unwrap();
    }

    #[test]
    fn guarded_methods_and_closures_disable_conditional_forced_inlining() {
        for text in [
            "impl Thing { #[cfg_attr(all(), inline(always))] fn f() -> u8 { 11 } }",
            "trait Thing { #[cfg_attr(all(), cfg_attr(all(), inline(always)), allow(unused))] fn f() -> u8 { 11 } }",
            "fn outer() { let f = #[inline(always)] || 11; }",
        ] {
            let only = mutant(span_of(text, "11"), 1, "12", Shape::Expr);

            let out = instrument(text, &[&only]).unwrap();

            assert!(out.contains("inline(never )"), "{out}");
            assert!(!out.contains("inline(always)"), "{out}");
            assert!(out.contains("(if ::gamma_rt::a(1u32) { 12 } else { 11 })"), "{out}");
            parse_file(&out).unwrap();
        }
    }

    #[test]
    fn functions_without_spliceable_guards_keep_their_original_inlining() {
        let text = "#[inline(always)] fn untouched() -> u8 { 11 }";
        let invalid = mutant(text.len()..text.len() + 1, 1, "12", Shape::Expr);
        for selection in [Vec::new(), vec![&invalid]] {
            let (out, guards) = instrument_with_guards(text, &selection).unwrap();
            assert_eq!(out, text);
            assert!(guards.is_empty());
        }
    }

    #[test]
    fn inline_selection_handles_enclosing_sites_and_disjoint_functions() {
        let body = "{\n    #[inline(always)] fn nested() -> u8 { 11 }\n    nested()\n}";
        let text = format!(
            "#[inline(always)] fn outer() -> u8 {body}\n\
             #[inline(always)] fn untouched() -> u8 {{ 22 }}\n\
             #[inline(always)] fn last() -> u8 {{ 33 }}"
        );
        let outer = mutant(span_of(&text, body), 1, "0", Shape::Block);
        let nested = mutant(span_of(&text, "11"), 2, "12", Shape::Expr);
        let last = mutant(span_of(&text, "33"), 3, "34", Shape::Expr);

        let out = instrument(&text, &[&last, &outer, &nested]).unwrap();

        for name in ["outer", "nested", "last"] {
            assert!(out.contains(&format!("#[inline(never )] fn {name}()")), "{out}");
        }
        assert!(out.contains("#[inline(always)] fn untouched() -> u8 { 22 }"), "{out}");
        parse_file(&out).unwrap();
    }

    /// Every `else` arm of an `IterBlock` must be wrapped, not only the one holding the original.
    ///
    /// This is the invariant that makes the shape work, and it is not obvious. Wrapping just the
    /// innermost arm looks right and compiles for a single mutant, but a second mutant on the same
    /// site nests a whole `Either` into the outer `else`, and the outer `if` then has
    /// `Either<Empty<_>, _>` against `Either<Once<_>, _>` — two types, so the build fails and both
    /// mutants are withdrawn as unviable. Nothing else in the suite would notice, because the
    /// single-mutant case stays green.
    #[test]
    fn every_else_arm_of_an_iterator_body_is_wrapped_so_that_two_mutants_still_agree_on_a_type() {
        let text = "fn f() -> impl Iterator<Item = u32> { 0..10 }\n";
        let empty = mutant(36..45, 1, "core::iter::empty()", Shape::IterBlock);
        let once = mutant(36..45, 2, "core::iter::once(0)", Shape::IterBlock);

        let out = instrument(text, &[&empty, &once]).expect("instrumented");

        assert_eq!(
            out.matches("::gamma_rt::Either::R(").count(),
            2,
            "one wrapper per guard, not one for the whole site: {out}"
        );
        assert_eq!(out.matches("::gamma_rt::Either::L(").count(), 2, "{out}");

        // The original body is the innermost thing, still intact inside the wrappers.
        assert!(out.contains("::gamma_rt::Either::R({ 0..10 })"), "{out}");
    }

    /// A body wrapped this way has to parse, and braces are easy to get wrong by one.
    #[test]
    fn an_instrumented_iterator_body_is_still_balanced_rust() {
        let text = "fn f() -> impl Iterator<Item = u32> { 0..10 }\n";
        let only = mutant(36..45, 1, "core::iter::empty()", Shape::IterBlock);

        let out = instrument(text, &[&only]).expect("instrumented");

        let _parsed = parse_file(&out).expect("the instrumented form must parse");
    }

    #[test]
    fn an_iterator_expression_wraps_both_types_without_becoming_a_block() {
        let text = "fn f() -> usize { (0..10).rev().count() }\n";
        let site = span_of(text, "(0..10).rev()");
        let only = mutant(site, 1, "(0..10)", Shape::IterExpr);

        let out = instrument(text, &[&only]).expect("instrumented");

        assert!(out.contains("(if ::gamma_rt::a(1u32) { ::gamma_rt::Either::L((0..10))"), "{out}");
        assert!(out.contains("::gamma_rt::Either::R((0..10).rev()) })"), "{out}");
        let _parsed = parse_file(&out).expect("the instrumented iterator expression must parse");
    }

    #[test]
    fn guards_report_the_lines_they_actually_landed_on() {
        let text = "fn a() {}\nlet x = 1;\nv.push(1);\n";
        let first = mutant(18..19, 3, "0", Shape::Expr);
        let second = mutant(21..31, 9, "", Shape::Stmt);

        let (_out, guards) = instrument_with_guards(text, &[&first, &second]).expect("instrumented");

        assert_eq!(guards.get(&3).map(|guard| guard.site.start.line()), Some(2));
        assert_eq!(guards.get(&9).map(|guard| guard.site.start.line()), Some(3));
        assert_eq!(guards.len(), 2);
    }

    /// A byte-counting regression would report the wrong column for anything past a multibyte
    /// character, and a missing one-based `+ 1` would report one column short — both silent while
    /// every ASCII-only test in this file stays green. `é` (2 bytes) sits before the mutation site
    /// and inside it, on the same line, so both the leading-prefix count and the site's own
    /// character count are exercised; the expected positions are hand-derived from the exact
    /// guard template `render` emits (`(if `, `GUARD_PATH`, `(1u32) { `, the replacement, `
    /// } else { `, the original text, ` })`), not from the code under test.
    #[test]
    fn guard_positions_count_unicode_characters_not_bytes() {
        let text = "fn f() -> i32 {\n    let x = 1;\n    é_café + 1\n}\n";
        let site = span_of(text, "café + 1");
        let only = mutant(site, 1, "0", Shape::Expr);

        let (_out, guards) = instrument_with_guards(text, &[&only]).expect("instrumented");
        let guard = guards.get(&1).expect("recorded").clone();

        assert_eq!(guard.site, at(3, 7)..at(3, 55));

        let mutated = guard.mutated.expect("a replacement was recorded");

        assert_eq!(mutated, at(3, 33)..at(3, 34));
    }

    /// Zero is not a position, and the constructor that takes one-based numbers has to say so
    /// rather than accept a value that would compare as before the first character of the file.
    #[test]
    fn a_one_based_position_rejects_a_zero_coordinate() {
        assert_eq!(Position::new(0, 1), None);
        assert_eq!(Position::new(1, 0), None);
        assert_eq!(Position::new(0, 0), None);

        let first = Position::new(1, 1).expect("line one column one is a position");

        assert_eq!(first.line(), 1);
        assert_eq!(first.column(), 1);
    }

    /// The sweep counts from zero, so the conversion adds one — and a count too large for `u32`
    /// has to saturate at the top rather than wrap around to the start of the file.
    #[test]
    fn a_zero_based_count_becomes_the_position_after_it() {
        let origin = Position::from_zero_based(0, 0);

        assert_eq!((origin.line(), origin.column()), (1, 1));

        let inside = Position::from_zero_based(4, 11);

        assert_eq!((inside.line(), inside.column()), (5, 12));

        let beyond = Position::from_zero_based(usize::MAX, usize::MAX);

        assert_eq!((beyond.line(), beyond.column()), (u32::MAX, u32::MAX));
    }

    /// Positions order as the text reads: by line first, and only then by column, which is what
    /// every containment test in the diagnostic-attribution pass relies on.
    #[test]
    fn positions_order_by_line_before_column() {
        assert!(at(1, 99) < at(2, 1));
        assert!(at(2, 1) < at(2, 2));
        assert_eq!(at(7, 3), at(7, 3));
    }

    #[test]
    fn a_guard_reports_the_whole_range_it_spans() {
        let text = "fn f(a: i32, b: i32) -> bool {\n    a\n        < b\n}\n";
        let only = mutant(35..48, 1, "(a)\n        <= (b)", Shape::Expr);

        let (out, guards) = instrument_with_guards(text, &[&only]).expect("instrumented");
        let span = guards.get(&1).expect("recorded").clone();

        assert!(out.lines().count() > text.lines().count(), "the site should have grown");
        assert!(
            span.site.end.line() > span.site.start.line(),
            "a multi-line site should span multiple lines"
        );
    }

    #[test]
    fn a_nested_guard_lies_outside_its_enclosing_guards_mutated_branch() {
        // This is what lets a compile error be attributed exactly. An enclosing mutant that
        // replaces a whole function body is far likelier to break the build than the literal
        // nested inside it, so the two must be distinguishable: the enclosing mutant's own text
        // has to be disjoint from where the innocent nested guard sits.
        let text = "fn f() -> i32 {\n    0\n}\n";
        let outer = mutant(14..23, 1, "Default::default()", Shape::Block);
        let inner = mutant(20..21, 2, "1", Shape::Expr);

        let (_out, guards) = instrument_with_guards(text, &[&outer, &inner]).expect("instrumented");
        let outer = guards.get(&1).expect("outer recorded").clone();
        let inner = guards.get(&2).expect("inner recorded").clone();

        let replacement = outer.mutated.expect("the outer mutant has replacement text");

        assert!(
            outer.site.start <= inner.site.start && outer.site.end >= inner.site.end,
            "the outer site should enclose"
        );
        assert!(
            replacement.end <= inner.site.start || replacement.start >= inner.site.end,
            "the outer replacement must not overlap the nested guard"
        );
    }

    #[test]
    fn a_sibling_after_a_nested_site_attaches_to_the_enclosing_site() {
        let text = "abcdefghij";
        let outer = mutant(0..10, 1, "outer", Shape::Expr);
        let nested = mutant(1..3, 2, "nested", Shape::Expr);
        let sibling = mutant(4..6, 3, "sibling", Shape::Expr);

        let (out, guards) = instrument_with_guards(text, &[&outer, &nested, &sibling]).expect("nested siblings are unambiguous");
        let outer = guards.get(&1).expect("outer recorded");
        let nested = guards.get(&2).expect("nested recorded");
        let sibling = guards.get(&3).expect("sibling recorded");

        assert_eq!(out.matches("::gamma_rt::a(").count(), 3);
        assert!(outer.site.start <= nested.site.start && nested.site.end <= outer.site.end);
        assert!(outer.site.start <= sibling.site.start && sibling.site.end <= outer.site.end);
        assert!(
            nested.site.end <= sibling.site.start,
            "the sibling must follow, not nest inside, the first child"
        );
    }

    #[test]
    fn a_guarded_site_that_grows_shifts_the_guards_below_it() {
        // The first site emits both the mutated text and the original, so the file gets longer and
        // the second guard sits well below the line its mutant was written on.
        let text = "fn f(a: i32, b: i32) -> bool {\n    a\n        < b\n}\nfn g() -> i32 { 1 }\n";
        let first = mutant(35..48, 1, "(a)\n        <= (b)", Shape::Expr);
        let second = mutant(67..68, 2, "0", Shape::Expr);

        let (out, guards) = instrument_with_guards(text, &[&first, &second]).expect("instrumented");
        let found = out
            .lines()
            .position(|line| line.contains("a(2u32)"))
            .and_then(|at| u32::try_from(at + 1).ok());

        assert_eq!(guards.get(&2).map(|guard| guard.site.start.line()), found);
        assert_ne!(
            guards.get(&2).map(|guard| guard.site.start.line()),
            Some(5),
            "the guard should not be on its source line"
        );
    }
    use syn::parse_file;

    fn mutant(span: Range<usize>, ordinal: u32, replacement: &str, shape: Shape) -> Mutant {
        Mutant {
            ordinal,
            span,
            replacement: replacement.to_owned(),
            shape,
        }
    }

    #[test]
    fn continue_to_break_keeps_continue_as_the_tail_expression() {
        let text = "fn f() -> i32 { loop { let x = if true { continue } else { 1 }; return x } }\n";
        let site = span_of(text, "continue");
        let out = apply(text, &[mutant(site, 7, "break", Shape::Continue)]);

        assert!(out.contains("{ if ::gamma_rt::a(7u32) { break; } continue }"), "{out}");
        let _parsed = parse_file(&out).expect("the specialized guard must parse");
    }

    #[test]
    fn a_continue_guard_records_the_replacement_region() {
        let text = "fn f() { loop { continue; } }\n";
        let site = span_of(text, "continue");
        let replacement = mutant(site, 1, "break", Shape::Continue);

        let (out, guards) = instrument_with_guards(text, &[&replacement]).expect("instrumented");
        let mutated = guards
            .get(&1)
            .expect("recorded")
            .mutated
            .clone()
            .expect("a non-deletion replacement has a diagnostic region");
        let start = out.find("break").expect("the replacement is present");
        let prefix = &out[..start];
        let line = u32::try_from(prefix.lines().count()).expect("the fixture has few lines");
        let column = u32::try_from(prefix.rsplit('\n').next().expect("a prefix has a final line").chars().count() + 1)
            .expect("the fixture line is short");
        let expected = at(line, column)..at(line, column + 5);

        assert_eq!(mutated, expected);
    }

    #[test]
    fn break_to_continue_keeps_break_as_the_tail_expression() {
        let text = "fn f() { loop { if true { break } } }\n";
        let site = span_of(text, "break");
        let out = apply(text, &[mutant(site, 8, "continue", Shape::Break)]);

        assert!(out.contains("{ if ::gamma_rt::a(8u32) { continue; } break }"), "{out}");
        let _parsed = parse_file(&out).expect("the specialized guard must parse");
    }

    fn apply(text: &str, mutants: &[Mutant]) -> String {
        let refs: Vec<&Mutant> = mutants.iter().collect();

        instrument(text, &refs).unwrap()
    }

    fn span_of(text: &str, needle: &str) -> Range<usize> {
        let start = text.find(needle).unwrap();

        start..start + needle.len()
    }

    #[test]
    fn no_mutants_leaves_the_text_untouched() {
        assert_eq!(apply("fn f() {}", &[]), "fn f() {}");
    }

    #[test]
    fn an_arm_site_becomes_a_guard_trailing_the_pattern() {
        let text = "fn f(v: Option<i32>) -> i32 { match v { Some(n) => n, _ => 0 } }";
        let out = apply(text, &[mutant(span_of(text, "Some(n)"), 4, "", Shape::Arm)]);

        // The arm has to keep its pattern: the body still binds `n`, so replacing the pattern
        // rather than qualifying it would not compile.
        assert!(out.contains("Some(n) if !::gamma_rt::a(4u32) => n"), "{out}");
    }

    #[test]
    fn a_guarded_arm_still_parses_as_rust() {
        let text = "fn f(v: Option<i32>) -> i32 { match v { Some(n) => n, _ => 0 } }";
        let out = apply(text, &[mutant(span_of(text, "Some(n)"), 4, "", Shape::Arm)]);

        _ = parse_file(&out).expect("the instrumented source does not parse");
    }

    #[test]
    fn two_arm_mutants_on_one_pattern_chain_with_and() {
        let text = "fn f(v: Option<i32>) -> i32 { match v { Some(n) => n, _ => 0 } }";
        let span = span_of(text, "Some(n)");
        let out = apply(text, &[mutant(span.clone(), 4, "", Shape::Arm), mutant(span, 5, "", Shape::Arm)]);

        // Repeating `if` would not parse. Only one mutant is ever active, so the conjunction is
        // never actually deciding between them, but it has to be syntactically well formed.
        assert!(out.contains("Some(n) if !::gamma_rt::a(4u32) && !::gamma_rt::a(5u32) =>"), "{out}");
        _ = parse_file(&out).expect("the instrumented source does not parse");
    }

    #[test]
    fn an_arm_guard_nests_inside_an_enclosing_expression_site() {
        let text = "fn f(v: Option<i32>) -> i32 { match v { Some(n) => n, _ => 0 } }";
        let whole = span_of(text, "match v { Some(n) => n, _ => 0 }");
        let arm = span_of(text, "Some(n)");
        let out = apply(text, &[mutant(whole, 1, "0", Shape::Expr), mutant(arm, 2, "", Shape::Arm)]);

        _ = parse_file(&out).expect("the instrumented source does not parse");
        assert!(out.contains("if ::gamma_rt::a(1u32) { 0 }"), "{out}");
        assert!(out.contains("Some(n) if !::gamma_rt::a(2u32) =>"), "{out}");
    }

    #[test]
    fn an_expression_site_becomes_a_parenthesized_guard() {
        let text = "fn f(a: i32, b: i32) -> bool { a < b }";
        let out = apply(text, &[mutant(span_of(text, "a < b"), 7, "(a) <= (b)", Shape::Expr)]);

        assert_eq!(
            out,
            "fn f(a: i32, b: i32) -> bool { (if ::gamma_rt::a(7u32) { (a) <= (b) } else { a < b }) }"
        );
    }

    #[test]
    fn returned_borrow_guards_preserve_branches_and_explicit_returns() {
        for body in [
            "&[Entry { id: 1 }]",
            "&[Entry { id: 1 }] as &[Entry]",
            "return &[Entry { id: 1 }];",
            "if flag { &[Entry { id: 1 }] } else { &[] }",
            "match flag { true => &[Entry { id: 1 }], false => &[] }",
        ] {
            let text = format!("fn f(flag: bool) -> &'static [Entry] {{ {body} }}");
            let mutation = mutant(span_of(&text, "1"), 7, "2", Shape::Expr);
            let (out, guards) = instrument_with_guards(&text, &[&mutation]).unwrap();
            parse_file(&out).unwrap();
            assert!(out.contains("$_original:expr) => { (2) }"), "{out}");
            assert!(out.contains("} else { &[Entry { id: 1 }] })"), "{out}");
            assert!(guards[&7].mutated.is_some());
            if body.starts_with("return") {
                assert!(out.contains("return ({ macro_rules!"), "{out}");
            }
        }
    }

    #[test]
    fn returned_borrow_relocation_preserves_mixed_sites_and_orders_shared_guards_by_ordinal() {
        let text = "fn f(flag: bool)->&'static [u8]{if flag { &[1,2] } else { &[] }}";
        let mutations = [
            mutant(span_of(text, "1"), 9, "3", Shape::Expr),
            mutant(span_of(text, "2"), 7, "4", Shape::Expr),
            mutant(
                span_of(text, "if flag").start + 3..span_of(text, "if flag").end,
                11,
                "false",
                Shape::Expr,
            ),
        ];
        let (out, guards) = instrument_with_guards(text, &mutations.iter().collect::<Vec<_>>()).unwrap();
        parse_file(&out).unwrap();
        assert!(out.contains("if (if ::gamma_rt::a(11u32) { false } else { flag })"), "{out}");
        assert!(
            out.find("::gamma_rt::a(7u32)").unwrap() < out.find("::gamma_rt::a(9u32)").unwrap(),
            "{out}"
        );
        assert!(out.contains("$_original:expr) => { (3) }"), "{out}");
        assert!(out.contains("$_original:expr) => { (4) }"), "{out}");
        assert!(out.contains("} else { &[1,2] }) })"), "{out}");
        assert_eq!(guards.len(), 3);
    }

    #[test]
    fn returned_borrow_relocation_reports_new_partial_overlaps_as_errors() {
        let text = "fn f()->&'static [u8]{&[1,2]}";
        let inside = mutant(span_of(text, "1"), 7, "3", Shape::Expr);
        let crossing = mutant(span_of(text, "2]}"), 9, "4", Shape::Expr);
        let error = instrument_with_guards(text, &[&inside, &crossing]).unwrap_err();
        assert!(error.to_string().contains("overlap without nesting"), "{error}");
    }

    #[test]
    fn local_borrows_keep_temporary_lifetime_extension_and_runtime_operand_guards() {
        for body in [
            "let value = &[Entry { id: 1 }]; consume(value);",
            "let value = &mut [Entry { id: 1 }]; consume(value);",
            "consume(&[Entry { id: 1 }]);",
        ] {
            let text = format!("fn f() {{ {body} }}");
            let out = apply(&text, &[mutant(span_of(&text, "1"), 7, "2", Shape::Expr)]);
            parse_file(&out).unwrap();
            assert!(out.contains("Entry { id: (if ::gamma_rt::a(7u32) { 2 } else { 1 }) }"), "{out}");
        }
    }

    #[test]
    fn borrowed_opaque_closures_do_not_duplicate_their_anonymous_types() {
        let text = "fn f() -> &'static [impl Fn() -> u8] { &[|| 1] }";
        let out = apply(text, &[mutant(span_of(text, "1"), 7, "2", Shape::Expr)]);
        parse_file(&out).unwrap();
        assert!(out.contains("&[|| (if ::gamma_rt::a(7u32) { 2 } else { 1 })]"), "{out}");
    }

    #[test]
    fn the_guarded_expression_still_parses_as_rust() {
        let text = "fn f(a: i32, b: i32) -> bool { a < b }";
        let out = apply(text, &[mutant(span_of(text, "a < b"), 7, "(a) <= (b)", Shape::Expr)]);

        _ = parse_file(&out).expect("the instrumented source does not parse");
    }

    #[test]
    fn ci_block_leading_classification_preserves_nonblock_and_prefixed_expressions() {
        for source in [
            "value",
            "value + 1",
            "value as usize",
            "/* comment */ value + 1",
            "/* comment */ value as usize",
            "/* comment */ (value + 1) as usize",
            "/* comment */ -value + 1",
            "{ value }",
            "unsafe { value }",
            "const { 1 }",
            "if flag { 1 } else { 2 }",
            "match flag { _ => 1 }",
            "loop { break 1 }",
            "while flag {}",
            "for value in values {}",
            "try { value }",
        ] {
            assert!(!super::block_leading_expression(source), "{source}");
        }
        for source in [
            "  { value } + 1",
            "{ value } + 1 + 2",
            "{ value } as usize as u64",
            "/* comment */ { value } + 1",
            "const { 1 } + 1",
            "while flag {} == ()",
            "for value in values {} == ()",
            "try { value } == other",
        ] {
            assert!(super::block_leading_expression(source), "{source}");
            let text = format!("fn f() {{ consume({source}); }}");
            let out = apply(&text, &[mutant(span_of(&text, source), 1, "other", Shape::Expr)]);
            assert_eq!(
                out,
                format!("fn f() {{ consume((if ::gamma_rt::a(1u32) {{ other }} else {{ ({source}) }})); }}")
            );
        }
    }

    #[test]
    fn ci_iterator_expression_keeps_its_original_branch_without_expression_only_grouping() {
        let text = "fn f() { consume({ values } + other); }";
        assert_eq!(
            apply(text, &[mutant(span_of(text, "{ values } + other"), 1, "empty()", Shape::IterExpr)]),
            "fn f() { consume((if ::gamma_rt::a(1u32) { ::gamma_rt::Either::L(empty()) } else { ::gamma_rt::Either::R({ values } + other) })); }"
        );
    }

    #[test]
    fn block_leading_expression_branches_preserve_expression_grammar() {
        for expression in [
            "unsafe { read() } == 0",
            "{ value } + 1",
            "if condition { 1 } else { 2 } == 1",
            "match value { _ => 1 } == 1",
            "loop { break 1 } == 1",
            "unsafe { read() } as usize",
            "'value: { break 'value 1 } == 1",
            "#[allow(unused_braces)] { value } + 1",
            "if condition { match flag { true => 1, false => 2 } } else { 3 } + 1",
            "match flag { true => if condition { 1 } else { 2 }, false => 3 } + 1",
        ] {
            let text = format!("fn f() {{ consume({expression}); }}");
            let out = apply(&text, &[mutant(span_of(&text, expression), 1, "other", Shape::Expr)]);
            assert!(out.contains(&format!("else {{ ({expression}) }}")), "{out}");
            assert!(parse_file(&out).is_ok(), "{out}");
        }
    }

    #[test]
    fn a_guard_in_condition_position_parses() {
        // Without the parentheses this would be `if { .. } { .. }`, which Rust rejects.
        let text = "fn f(a: i32, b: i32) { if a < b { g(); } }";
        let out = apply(text, &[mutant(span_of(text, "a < b"), 1, "(a) <= (b)", Shape::Expr)]);

        _ = parse_file(&out).expect("the instrumented source does not parse");
    }

    #[test]
    fn keyword_prefixed_identifiers_do_not_trigger_block_grouping() {
        for expression in [
            "if_value + match_value",
            "loop_value + const_value",
            "for_value + while_value",
            "unsafe_value as usize",
        ] {
            let text = format!("fn f() {{ consume({expression}); }}");
            let out = apply(&text, &[mutant(span_of(&text, expression), 1, "other", Shape::Expr)]);
            assert!(out.contains(&format!("else {{ {expression} }}")), "{out}");
            assert!(parse_file(&out).is_ok(), "{out}");
        }
    }

    #[test]
    fn two_mutants_on_one_span_nest_rather_than_collide() {
        let text = "fn f(a: i32, b: i32) -> bool { a < b }";
        let site = span_of(text, "a < b");
        let out = apply(
            text,
            &[
                mutant(site.clone(), 1, "(a) <= (b)", Shape::Expr),
                mutant(site, 2, "(a) > (b)", Shape::Expr),
            ],
        );

        assert!(out.contains("::gamma_rt::a(1u32)"));
        assert!(out.contains("::gamma_rt::a(2u32)"));
        _ = parse_file(&out).expect("the instrumented source does not parse");
    }

    #[test]
    fn a_nested_site_is_instrumented_only_in_the_default_branch() {
        // `a + b < c`: the `<` site contains the `+` site. Exactly one mutant is live per process,
        // so the `<` replacement can use plain operands; only the fall-through arm needs children.
        let text = "fn f(a: i32, b: i32, c: i32) -> bool { a + b < c }";
        let out = apply(
            text,
            &[
                mutant(span_of(text, "a + b < c"), 1, "(a + b) <= (c)", Shape::Expr),
                mutant(span_of(text, "a + b"), 2, "(a) - (b)", Shape::Expr),
            ],
        );

        assert_eq!(out.matches("::gamma_rt::a(2u32)").count(), 1);

        let then_arm = out.split("else").next().unwrap();

        assert!(!then_arm.contains("a(2u32)"));
        _ = parse_file(&out).expect("the instrumented source does not parse");
    }

    #[test]
    fn nesting_does_not_grow_exponentially() {
        // Three nested sites encode three guards, not eight.
        let text = "fn f(a: i32, b: i32, c: i32, d: i32) -> bool { a + b * c < d }";
        let out = apply(
            text,
            &[
                mutant(span_of(text, "a + b * c < d"), 1, "(a + b * c) <= (d)", Shape::Expr),
                mutant(span_of(text, "a + b * c"), 2, "(a) - (b * c)", Shape::Expr),
                mutant(span_of(text, "b * c"), 3, "(b) / (c)", Shape::Expr),
            ],
        );

        assert_eq!(out.matches("::gamma_rt::a(").count(), 3);
        _ = parse_file(&out).expect("the instrumented source does not parse");
    }

    #[test]
    fn a_block_site_stays_a_block() {
        let text = "fn f() -> i32 { compute() }";
        let out = apply(text, &[mutant(span_of(text, "{ compute() }"), 4, "0", Shape::Block)]);

        assert!(out.contains("{ if ::gamma_rt::a(4u32) { 0 } else {"));
        _ = parse_file(&out).expect("the instrumented source does not parse");
    }

    #[test]
    fn a_block_site_containing_an_expression_site_nests() {
        let text = "fn f(a: i32) -> i32 { a + 1 }";
        let out = apply(
            text,
            &[
                mutant(span_of(text, "{ a + 1 }"), 1, "0", Shape::Block),
                mutant(span_of(text, "a + 1"), 2, "(a) - (1)", Shape::Expr),
            ],
        );

        assert_eq!(out.matches("::gamma_rt::a(").count(), 2);
        _ = parse_file(&out).expect("the instrumented source does not parse");
    }

    #[test]
    fn a_statement_site_is_skipped_when_active() {
        let text = "fn f(v: &mut Vec<i32>) { v.push(1); }";
        let out = apply(text, &[mutant(span_of(text, "v.push(1);"), 9, "", Shape::Stmt)]);

        assert!(out.contains("if !::gamma_rt::a(9u32) { v.push(1); }"));
        _ = parse_file(&out).expect("the instrumented source does not parse");
    }

    #[test]
    fn sites_are_spliced_at_the_right_offsets_when_there_are_several() {
        let text = "fn f(a: i32, b: i32) -> i32 { let x = a + b; let y = a - b; x * y }";
        let out = apply(
            text,
            &[
                mutant(span_of(text, "a + b"), 1, "(a) - (b)", Shape::Expr),
                mutant(span_of(text, "a - b"), 2, "(a) + (b)", Shape::Expr),
            ],
        );

        assert!(out.contains("let x = (if ::gamma_rt::a(1u32)"));
        assert!(out.contains("let y = (if ::gamma_rt::a(2u32)"));
        _ = parse_file(&out).expect("the instrumented source does not parse");
    }

    #[test]
    fn text_outside_every_site_is_preserved_exactly() {
        let text = "// a comment\nfn f(a: i32) -> i32 { a + 1 }\n// trailing\n";
        let out = apply(text, &[mutant(span_of(text, "a + 1"), 1, "(a) - (1)", Shape::Expr)]);

        assert!(out.starts_with("// a comment\n"));
        assert!(out.ends_with("// trailing\n"));
    }

    #[test]
    fn a_span_beyond_the_text_is_skipped_rather_than_spliced() {
        let text = "fn f() {}";

        assert_eq!(apply(text, &[mutant(100..200, 1, "0", Shape::Expr)]), text);
    }

    #[test]
    fn an_empty_span_is_skipped() {
        let text = "fn f() {}";

        assert_eq!(apply(text, &[mutant(3..3, 1, "0", Shape::Expr)]), text);
    }

    /// A span landing inside a character is not a span this file can splice.
    ///
    /// Every offset is within the text, so a length check alone lets it through — and then every
    /// slice taken from it is `None`, which as an empty string erases the region instead of
    /// splicing it. That is worse than a wrong-offset splice: whole functions vanish from the
    /// instrumented copy, the build fails somewhere unrelated, and nothing in the pipeline can
    /// attribute it, because the guard the invariant check looks for was written correctly.
    #[test]
    fn a_span_bisecting_a_character_is_skipped_rather_than_deleting_the_region() {
        let text = "fn f() -> usize { let s = \"ππ\"; s.len() }";
        let start = text.find('π').expect("the fixture holds a multi-byte character");

        assert!(!text.is_char_boundary(start + 1), "the premise is an endpoint inside a character");

        assert_eq!(apply(text, &[mutant(start..start + 1, 1, "0", Shape::Expr)]), text);
        assert_eq!(apply(text, &[mutant(start + 1..text.len(), 2, "0", Shape::Expr)]), text);
    }

    #[test]
    fn overlapping_sites_are_rejected() {
        let text = "fn f(a: i32, b: i32, c: i32) -> i32 { a + b + c }";
        let left = span_of(text, "a + b");
        let right = span_of(text, "b + c");
        let result = instrument(text, &[&mutant(left, 1, "x", Shape::Expr), &mutant(right, 2, "y", Shape::Expr)]);

        _ = result.expect_err("the instrumentation was expected to fail");
    }

    #[test]
    fn multibyte_text_is_spliced_on_byte_boundaries() {
        let text = "fn f(a: i32) -> i32 { /* π ≈ 3 */ a + 1 }";
        let out = apply(text, &[mutant(span_of(text, "a + 1"), 1, "(a) - (1)", Shape::Expr)]);

        assert!(out.contains("π ≈ 3"));
        _ = parse_file(&out).expect("the instrumented source does not parse");
    }

    #[test]
    fn ordinals_are_emitted_in_order_within_a_span() {
        let text = "fn f(a: i32, b: i32) -> bool { a < b }";
        let site = span_of(text, "a < b");
        let out = apply(
            text,
            &[
                mutant(site.clone(), 5, "(a) > (b)", Shape::Expr),
                mutant(site, 3, "(a) <= (b)", Shape::Expr),
            ],
        );

        assert!(out.find("a(3u32)").unwrap() < out.find("a(5u32)").unwrap());
    }
}
