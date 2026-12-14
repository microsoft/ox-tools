// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Test-only failures at process lifecycle boundaries the host cannot refuse on demand.

use core::cell::RefCell;
use core::time::Duration;
use std::rc::Rc;
use std::time::Instant;

/// A process lifecycle operation a test can ask to fail once on its own thread.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fault {
    /// Moving an already-spawned child into its containment boundary is refused.
    Adopt,

    /// The interrupt registry refuses a freshly spawned child's registration.
    #[cfg(unix)]
    Watch,

    /// Installing containment before a spawn is refused.
    Prepare,

    /// Creating a requested accounting boundary is refused.
    Boundary,

    /// The spawn window refuses to open.
    Window,

    /// Terminating a contained subtree reports a cleanup failure.
    Terminate,

    /// Creating the Windows containment job is refused.
    #[cfg(all(any(test, feature = "fault-injection"), windows))]
    JobCreate,

    /// Assigning the suspended child to its Windows job is refused.
    #[cfg(all(any(test, feature = "fault-injection"), windows))]
    JobAssign,

    /// Resuming the suspended child after job assignment is refused.
    #[cfg(all(any(test, feature = "fault-injection"), windows))]
    JobResume,

    /// Starting the stderr capture thread is refused.
    #[cfg(any(test, feature = "fault-injection"))]
    StderrReader,

    /// Waiting for captured output reports an operating-system failure.
    #[cfg(any(test, feature = "fault-injection"))]
    OutputWait,

    /// Sweeping a completed subtree reports an operating-system failure.
    #[cfg(any(test, feature = "fault-injection"))]
    Sweep,

    /// Cleanup after refusing adoption reports an additional failure.
    #[cfg(any(test, feature = "fault-injection"))]
    AbandonCleanup,

    /// Querying a child status reports an operating-system failure.
    #[cfg(any(test, feature = "fault-injection"))]
    TryWait,

    /// Killing a child reports an operating-system failure.
    #[cfg(any(test, feature = "fault-injection"))]
    Kill,
}

/// Arms `fault` on this thread until the returned value is dropped.
#[must_use = "the fault is disarmed as soon as this is dropped"]
pub fn arm(fault: Fault) -> Armed {
    ripe_at(fault, Instant::now())
}

/// Arms `fault` on this thread after `delay` has elapsed.
#[must_use = "the fault is disarmed as soon as this is dropped"]
pub fn arm_late(fault: Fault, delay: Duration) -> Armed {
    ripe_at(fault, Instant::now() + delay)
}

fn ripe_at(fault: Fault, ripe: Instant) -> Armed {
    let token = Rc::new(());
    ARMED.with_borrow_mut(|armed| armed.push((fault, ripe, Rc::clone(&token))));

    Armed(token)
}

pub(crate) fn fired(fault: Fault) -> bool {
    fired_at(fault, Instant::now())
}

fn fired_at(fault: Fault, now: Instant) -> bool {
    ARMED.with_borrow_mut(|armed| {
        armed
            .iter()
            .position(|(candidate, ripe, _token)| *candidate == fault && *ripe <= now)
            .map(|at| armed.remove(at))
            .is_some()
    })
}

fn disarm(token: &Rc<()>) {
    ARMED.with_borrow_mut(|armed| {
        if let Some(at) = armed.iter().position(|(_candidate, _ripe, candidate)| Rc::ptr_eq(candidate, token)) {
            let _spent = armed.remove(at);
        }
    });
}

/// Keeps one fault armed until it fires or this guard is dropped.
#[derive(Debug)]
pub struct Armed(Rc<()>);

impl Drop for Armed {
    fn drop(&mut self) {
        disarm(&self.0);
    }
}

thread_local! {
    static ARMED: RefCell<Vec<(Fault, Instant, Rc<()>)>> = const { RefCell::new(Vec::new()) };
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn a_fault_fires_once() {
        let armed = arm(Fault::Adopt);

        assert!(fired(Fault::Adopt));
        assert!(!fired(Fault::Adopt));

        drop(armed);
    }

    #[test]
    fn dropping_a_spent_guard_preserves_a_second_arming_of_the_same_fault() {
        let first = arm(Fault::Prepare);
        let _second = arm(Fault::Prepare);
        assert!(fired(Fault::Prepare));
        drop(first);
        assert!(fired(Fault::Prepare));
        assert!(!fired(Fault::Prepare));
    }

    #[test]
    fn nothing_fires_unasked() {
        assert!(!fired(Fault::Adopt));
    }

    #[test]
    fn one_fault_does_not_stand_in_for_another() {
        let _armed = arm(Fault::Prepare);

        assert!(!fired(Fault::Adopt));
        assert!(!fired(Fault::Boundary));
        assert!(fired(Fault::Prepare));
    }

    #[test]
    fn an_unfired_fault_does_not_outlive_its_guard() {
        drop(arm(Fault::Prepare));

        assert!(!fired(Fault::Prepare));
    }

    #[test]
    fn faults_do_not_displace_each_other() {
        let _adopt = arm(Fault::Adopt);
        let _window = arm(Fault::Window);

        assert!(fired(Fault::Window));
        assert!(fired(Fault::Adopt));
    }

    #[test]
    fn faults_are_thread_local() {
        let _armed = arm(Fault::Adopt);
        let elsewhere = std::thread::spawn(|| fired(Fault::Adopt)).join().expect("the probe thread");

        assert!(!elsewhere);
        assert!(fired(Fault::Adopt));
    }

    #[test]
    fn a_delayed_fault_waits_and_then_fires_once() {
        let now = Instant::now();
        let ripe = now + Duration::from_millis(25);
        let _armed = ripe_at(Fault::Window, ripe);

        assert!(!fired_at(Fault::Window, now));
        assert!(fired_at(Fault::Window, ripe));
        assert!(!fired_at(Fault::Window, ripe));
    }

    #[test]
    fn a_delayed_fault_that_never_fired_does_not_outlive_its_guard() {
        let now = Instant::now();
        let ripe = now + Duration::from_millis(25);
        drop(ripe_at(Fault::Window, ripe));

        assert!(!fired_at(Fault::Window, ripe));
    }
}
