// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

//! Exercises compiled function-entry guards and returned borrows, including under Miri.

extern crate self as gamma_rt;

use std::cell::{Cell, RefCell};
use std::task::{Context, Poll, Waker};

use cargo_gamma_engine::ops::collect::Shape;
use cargo_gamma_engine::schema::{AssignedMutant, Ordinal, instrument_with_function_guards};
use quote::ToTokens as _;
use syn::{ImplItem, Item, TraitItem, parse_file};

#[expect(
    unused_braces,
    unused_parens,
    clippy::collapsible_else_if,
    clippy::needless_bool,
    clippy::unused_async,
    clippy::unused_self,
    reason = "the compiled schema preserves async, unsafe, borrowed, and method signatures and exact generated nested guard tokens"
)]
#[path = "fixtures/correctness/function_entries.expected.rs"]
mod function_entries;

impl function_entries::Switch for function_entries::Host {}

thread_local! {
    static ACTIVE: Cell<u32> = const { Cell::new(0) };
    static FUNCTION_ENTRIES: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
}

pub fn f(ordinal: u32) {
    FUNCTION_ENTRIES.with_borrow_mut(|entries| entries.push(ordinal));
}

#[must_use]
pub fn a(ordinal: u32) -> bool {
    ACTIVE.get() == ordinal
}

fn active<T>(ordinal: u32, run: impl FnOnce() -> T) -> T {
    struct Reset(u32);
    impl Drop for Reset {
        fn drop(&mut self) {
            ACTIVE.set(self.0);
        }
    }
    let _reset = Reset(ACTIVE.replace(ordinal));
    run()
}

fn ready<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    match future.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("the fixture contains no suspension point"),
    }
}

#[test]
fn function_entry_guards_preserve_async_methods_and_returned_borrows() {
    use function_entries::Switch as _;

    FUNCTION_ENTRIES.with_borrow_mut(Vec::clear);
    let future = function_entries::polled(true);
    assert!(FUNCTION_ENTRIES.with_borrow(Vec::is_empty));
    assert!(ready(future));
    assert!(!active(1, || ready(function_entries::polled(true))));
    // SAFETY: this fixture only returns its argument.
    assert!(unsafe { function_entries::unchecked(true) });
    // SAFETY: the active branch only returns false.
    assert!(!active(2, || unsafe { function_entries::unchecked(true) }));
    assert_eq!(function_entries::shared(), [7, 9]);
    assert_eq!(active(3, function_entries::shared), [0_i32; 0]);
    let mut values = [1, 2, 3];
    assert_eq!(function_entries::exclusive(&mut values), [2, 3]);
    assert_eq!(active(4, || function_entries::exclusive(&mut values)), [1, 2, 3]);
    assert!(function_entries::Host.accepts(true));
    assert!(!active(5, || function_entries::Host.accepts(true)));
    assert!(function_entries::Host.enabled());
    assert!(!active(6, || function_entries::Host.enabled()));
    assert_eq!(FUNCTION_ENTRIES.take(), [1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6]);
}

#[test]
fn promoted_borrow_guards_preserve_scalar_and_aggregate_replacements() {
    FUNCTION_ENTRIES.with_borrow_mut(Vec::clear);
    assert_eq!(active(7, function_entries::shared), [8, 9]);
    assert_eq!(active(8, function_entries::shared), [7, 10]);
    assert_eq!(active(9, function_entries::shared), [11, 12]);
    assert_eq!(active(10, function_entries::shared), [13, 14]);
    assert_eq!(FUNCTION_ENTRIES.take(), [3, 3, 3, 3]);
}

#[test]
fn function_entry_schema_matches_the_compiled_fixture() {
    let source = include_str!("fixtures/correctness/function_entries.rs");
    let file = parse_file(source).unwrap();
    let bodies = file
        .items
        .iter()
        .flat_map(|item| match item {
            Item::Fn(function) => vec![&*function.block],
            Item::Impl(item) => item
                .items
                .iter()
                .filter_map(|item| match item {
                    ImplItem::Fn(function) => Some(&function.block),
                    _ => None,
                })
                .collect(),
            Item::Trait(item) => item
                .items
                .iter()
                .filter_map(|item| match item {
                    TraitItem::Fn(function) => function.default.as_ref(),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        })
        .map(|body| body.brace_token.span.join().byte_range())
        .collect::<Vec<_>>();
    let replacements = ["false", "false", "&[]", "values", "false", "false"];
    assert_eq!(bodies.len(), replacements.len());
    let mut sites = bodies
        .iter()
        .zip(replacements)
        .enumerate()
        .map(|(index, (span, replacement))| {
            AssignedMutant::from_parts(Ordinal::new(u32::try_from(index + 1).unwrap()), span, replacement, Shape::Block)
        })
        .collect::<Vec<_>>();
    let literal = source.find("[7, 9]").unwrap() + 1;
    let literal = literal..literal + 1;
    sites.push(AssignedMutant::from_parts(
        Ordinal::new(7),
        &literal,
        // This must resolve to the fixture's macro, which occupies the renderer's first prefix.
        "__gamma_promoted0_select!()",
        Shape::Expr,
    ));
    let literal = literal.start + 3..literal.end + 3;
    sites.push(AssignedMutant::from_parts(Ordinal::new(8), &literal, "10", Shape::Expr));
    let array = source.find("[7, 9]").unwrap();
    let array = array..array + "[7, 9]".len();
    let borrow = array.start - 1..array.end;
    sites.push(AssignedMutant::from_parts(Ordinal::new(9), &borrow, "&[11, 12]", Shape::Expr));
    sites.push(AssignedMutant::from_parts(Ordinal::new(10), &array, "[13, 14]", Shape::Expr));
    let (rendered, guards, groups) = instrument_with_function_guards(source, &sites).unwrap();
    let tokens = |source: &str| parse_file(source).unwrap().into_token_stream().to_string();
    assert_eq!(
        tokens(&rendered),
        tokens(include_str!("fixtures/correctness/function_entries.expected.rs")),
        "generated schema:\n{rendered}"
    );
    assert_eq!(guards.len(), 10);
    assert_eq!(
        groups,
        (1..=6).map(|id| (id, id)).chain([(7, 3), (8, 3), (9, 3), (10, 3)]).collect()
    );
}
