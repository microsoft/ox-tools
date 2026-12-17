// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

//! Exercises compiled function-entry guards and returned borrows, including under Miri.

extern crate self as gamma_rt;

use std::cell::{Cell, RefCell};
use std::task::{Context, Poll, Waker};

#[expect(
    unused_braces,
    unused_parens,
    clippy::needless_bool,
    clippy::unused_async,
    clippy::unused_self,
    reason = "the compiled schema preserves async, unsafe, borrowed, and method signatures"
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
    assert_eq!(active(3, function_entries::shared), [0_usize; 0]);
    assert_eq!(active(7, function_entries::shared), [8, 9]);
    let mut values = [1, 2, 3];
    assert_eq!(function_entries::exclusive(&mut values), [2, 3]);
    assert_eq!(active(4, || function_entries::exclusive(&mut values)), [1, 2, 3]);
    assert!(function_entries::Host.accepts(true));
    assert!(!active(5, || function_entries::Host.accepts(true)));
    assert!(function_entries::Host.enabled());
    assert!(!active(6, || function_entries::Host.enabled()));
    assert_eq!(FUNCTION_ENTRIES.take(), [1, 1, 2, 2, 3, 3, 3, 4, 4, 5, 5, 6, 6]);
}
