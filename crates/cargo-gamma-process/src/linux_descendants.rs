// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Best-effort unsealed cleanup, including nextest's separate process groups.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};
use std::{io, thread};

use cargo_gamma_unsafe::process::{Process, Signal};
use cargo_gamma_unsafe::{group, interrupt};

// Each suspension/exit observation gets this budget; group discovery separately uses it as a
// rescan cutoff. Neither bounds an in-flight operation or the whole sweep. Polling more often
// trades additional procfs reads for earlier transition detection, not a test-execution deadline.
const OBSERVATION_BUDGET: Duration = Duration::from_secs(2);
const OBSERVATION_PAUSE: Duration = Duration::from_millis(1);

trait Processes {
    type Handle;

    fn now(&self) -> Instant;
    fn interrupted(&self) -> bool;
    fn id(handle: &Self::Handle) -> i32;
    fn parent(handle: &Self::Handle) -> i32;
    fn group(&mut self, handle: &Self::Handle) -> io::Result<Option<i32>>;
    fn members(&mut self, group: i32) -> (Vec<Self::Handle>, io::Result<()>);
    fn children(&mut self, parent: &Self::Handle) -> (Vec<Self::Handle>, io::Result<()>);
    fn stop_group(&mut self, group: i32) -> io::Result<()>;
    fn resume_group(&mut self, group: i32) -> io::Result<()>;
    fn signal(&mut self, process: &Self::Handle, signal: Signal) -> io::Result<()>;
    fn stopped(&mut self, process: &Self::Handle) -> io::Result<()>;
    fn exited(&mut self, process: &Self::Handle) -> io::Result<()>;
}

struct Native<'a> {
    cancelled: &'a dyn Fn() -> bool,
}

impl Processes for Native<'_> {
    type Handle = Process;

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn interrupted(&self) -> bool {
        (self.cancelled)()
    }

    fn id(handle: &Process) -> i32 {
        handle.id()
    }

    fn parent(handle: &Process) -> i32 {
        handle.parent()
    }

    fn group(&mut self, handle: &Process) -> io::Result<Option<i32>> {
        handle.group()
    }

    fn members(&mut self, group: i32) -> (Vec<Process>, io::Result<()>) {
        Process::members(group, &|| self.interrupted())
    }

    fn children(&mut self, parent: &Process) -> (Vec<Process>, io::Result<()>) {
        parent.children(&|| self.interrupted())
    }

    fn stop_group(&mut self, group: i32) -> io::Result<()> {
        group::stop(group)
    }

    fn resume_group(&mut self, group: i32) -> io::Result<()> {
        group::resume(group)
    }

    fn signal(&mut self, process: &Process, signal: Signal) -> io::Result<()> {
        process.send(signal)
    }

    fn stopped(&mut self, process: &Process) -> io::Result<()> {
        wait(process.id(), "stop", || process.threads_stopped(&|| self.interrupted()), &|| {
            self.interrupted()
        })
    }

    fn exited(&mut self, process: &Process) -> io::Result<()> {
        wait(process.id(), "exit", || process.threads_exited(&|| self.interrupted()), &|| {
            self.interrupted()
        })
    }
}

fn wait(id: i32, state: &str, mut observed: impl FnMut() -> io::Result<bool>, cancelled: &impl Fn() -> bool) -> io::Result<()> {
    wait_with(
        id,
        state,
        &mut observed,
        Instant::now,
        || thread::sleep(OBSERVATION_PAUSE),
        cancelled,
    )
}

fn wait_with(
    id: i32,
    state: &str,
    mut observed: impl FnMut() -> io::Result<bool>,
    now: impl Fn() -> Instant,
    mut pause: impl FnMut(),
    cancelled: &impl Fn() -> bool,
) -> io::Result<()> {
    let deadline = now() + OBSERVATION_BUDGET;
    loop {
        if cancelled() {
            return Err(interrupted());
        }
        if observed()? {
            return Ok(());
        }
        if cancelled() {
            return Err(interrupted());
        }
        if now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("process {id} did not {state} during cleanup"),
            ));
        }
        pause();
    }
}

fn interrupted() -> io::Error {
    io::Error::from(io::ErrorKind::Interrupted)
}

struct Node<H> {
    handle: H,
    // This permits child discovery; failure to confirm a stop does not remove the need to resume.
    stopped: bool,
}

// Retain identities before requesting suspension: a failed request/observation can still leave
// threads stopped. Explicit failure, cancellation and unwind paths attempt kill/resume for every
// retained identity and the reserved group before the enclosing interrupt owner may be released.
struct Sweep<'a, P: Processes, F: FnOnce() -> io::Result<()>> {
    processes: &'a mut P,
    group: i32,
    tree: Vec<Node<P::Handle>>,
    resume_on_drop: bool,
    kill_group: Option<F>,
}

impl<P: Processes, F: FnOnce() -> io::Result<()>> Sweep<'_, P, F> {
    fn freeze(&mut self, handle: P::Handle, result: &mut io::Result<()>) {
        // Retain the identity before any fallible action so even an interrupted stop can unwind.
        self.tree.push(Node { handle, stopped: false });
        if self.processes.interrupted() {
            return;
        }
        let node = self.tree.last_mut().expect("the preceding push added this identity");
        let stopped = self.processes.signal(&node.handle, Signal::Stop).and_then(|()| {
            if self.processes.interrupted() {
                Err(interrupted())
            } else {
                self.processes.stopped(&node.handle)
            }
        });
        node.stopped = stopped.is_ok();
        retain_error(result, stopped);
    }

    fn resume(&mut self) -> io::Result<()> {
        let mut result = Ok(());
        for node in self.tree.iter().rev() {
            retain_error(&mut result, self.processes.signal(&node.handle, Signal::Resume));
        }
        retain_error(&mut result, self.processes.resume_group(self.group));
        result
    }

    fn kill_group(&mut self) -> io::Result<()> {
        self.kill_group.take().map_or(Ok(()), |kill| kill())
    }

    fn drain(&mut self, result: &mut io::Result<()>) {
        for node in self.tree.iter().rev() {
            retain_error(result, self.processes.signal(&node.handle, Signal::Kill));
        }
        retain_error(result, self.kill_group());
        retain_error(result, self.resume());
    }

    fn cancel(&mut self, mut result: io::Result<()>) -> io::Result<()> {
        if !result.as_ref().is_err_and(|cause| cause.kind() == io::ErrorKind::Interrupted) {
            retain_error(&mut result, Err(interrupted()));
        }
        self.drain(&mut result);
        self.resume_on_drop = false;
        result
    }

    fn discover(&mut self, result: &mut io::Result<()>) {
        let mut seen = BTreeSet::new();
        let deadline = self.processes.now() + OBSERVATION_BUDGET;
        loop {
            if self.processes.interrupted() {
                return;
            }
            let (members, scanned) = self.processes.members(self.group);
            let scan_failed = scanned.is_err();
            retain_error(result, scanned);
            let mut added = false;
            for handle in members {
                if seen.insert(P::id(&handle)) {
                    self.freeze(handle, result);
                    added = true;
                }
            }
            if self.processes.interrupted() || scan_failed || !added {
                break;
            }
            if self.processes.now() >= deadline {
                retain_error(
                    result,
                    Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "cleanup deadline elapsed before group membership was confirmed stable",
                    )),
                );
                break;
            }
        }
        let mut next = 0;
        while next < self.tree.len() {
            if self.processes.interrupted() {
                return;
            }
            let node = &self.tree[next];
            if node.stopped {
                let (children, scanned) = self.processes.children(&node.handle);
                retain_error(result, scanned);
                for child in children {
                    if seen.insert(P::id(&child)) {
                        self.freeze(child, result);
                    }
                }
            }
            next += 1;
        }
    }
}

impl<P: Processes, F: FnOnce() -> io::Result<()>> Drop for Sweep<'_, P, F> {
    fn drop(&mut self) {
        if self.resume_on_drop {
            // Explicit completion reports resume errors; unwinding can only attempt best effort.
            self.drain(&mut Ok(()));
        }
    }
}

/// Freezes owned ancestry before discovery, ends escaped descendants individually, then the group.
///
/// The caller retains its unreaped leader until this finishes, reserving the original group.
/// Retained directory handles prevent signals from following recycled descendant PIDs. This is
/// not sealed containment: ancestry already lost before cleanup cannot be recovered.
///
/// # Errors
///
/// Returns discovery, suspension, signalling or exit-observation failures after still attempting
/// every known cleanup and the caller's group kill. Failed cleanup attempts to resume known
/// stopped tasks and the owned group; any resumption failures are included in the returned error.
/// Interruption stops discovery and observation waits, then drains known identities before the
/// cleanup owner can re-raise the terminal signal. An in-flight kernel operation may still block.
pub(crate) fn sweep(group: i32, kill_group: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let owner = interrupt::cleanup();
    sweep_with(
        &mut Native {
            cancelled: &|| owner.interrupted(),
        },
        group,
        kill_group,
    )
}

fn sweep_with<P: Processes>(processes: &mut P, group: i32, kill_group: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let mut sweep = Sweep {
        processes,
        group,
        tree: Vec::new(),
        resume_on_drop: true,
        kill_group: Some(kill_group),
    };
    if sweep.processes.interrupted() {
        return sweep.cancel(Ok(()));
    }
    let mut result = sweep.processes.stop_group(group);
    sweep.discover(&mut result);
    if sweep.processes.interrupted() {
        return sweep.cancel(result);
    }
    // A descendant can rejoin the original group and therefore be discovered as an initial
    // member, before its escaped ancestor. Order by retained parentage, not discovery order.
    let parents: BTreeMap<_, _> = sweep
        .tree
        .iter()
        .map(|node| (P::id(&node.handle), P::parent(&node.handle)))
        .collect();
    let mut ordered = Vec::new();
    for (index, node) in sweep.tree.iter().enumerate() {
        if sweep.processes.interrupted() {
            return sweep.cancel(result);
        }
        let mut depth = 0;
        let mut parent = P::parent(&node.handle);
        while let Some(ancestor) = parents.get(&parent) {
            if sweep.processes.interrupted() {
                return sweep.cancel(result);
            }
            depth += 1;
            if depth > parents.len() {
                retain_error(
                    &mut result,
                    Err(io::Error::new(io::ErrorKind::InvalidData, "cyclic cleanup parentage")),
                );
                break;
            }
            parent = *ancestor;
        }
        let escaped = match sweep.processes.group(&node.handle) {
            Ok(current) => current.is_some_and(|current| current != group),
            Err(cause) => {
                retain_error(&mut result, Err(cause));
                // Ownership is already established; still try identity-bound cleanup.
                true
            }
        };
        ordered.push((depth, index, escaped));
    }
    if sweep.processes.interrupted() {
        return sweep.cancel(result);
    }
    ordered.sort_by_key(|(depth, _node, _escaped)| *depth);
    for (_depth, index, _escaped) in ordered.iter().rev().filter(|(_depth, _node, escaped)| *escaped) {
        if sweep.processes.interrupted() {
            return sweep.cancel(result);
        }
        let node = &sweep.tree[*index];
        let killed = sweep.processes.signal(&node.handle, Signal::Kill);
        retain_error(&mut result, killed);
        if !sweep.processes.interrupted() {
            retain_error(&mut result, sweep.processes.exited(&node.handle));
        }
    }
    if sweep.processes.interrupted() {
        return sweep.cancel(result);
    }
    retain_error(&mut result, sweep.kill_group());
    for (_depth, index, _escaped) in ordered.iter().filter(|(_depth, _node, escaped)| !escaped) {
        if sweep.processes.interrupted() {
            return sweep.cancel(result);
        }
        let node = &sweep.tree[*index];
        retain_error(&mut result, sweep.processes.exited(&node.handle));
    }
    if sweep.processes.interrupted() {
        return sweep.cancel(result);
    }
    if result.is_err() {
        retain_error(&mut result, sweep.resume());
    }
    sweep.resume_on_drop = false;
    result
}

fn retain_error(result: &mut io::Result<()>, operation: io::Result<()>) {
    if let Err(cause) = operation {
        *result = Err(match result.as_ref() {
            Ok(()) => cause,
            Err(primary) => io::Error::new(primary.kind(), format!("{primary}; cleanup also failed: {cause}")),
        });
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use super::*;

    #[derive(Clone)]
    struct Handle(i32, i32, i32);

    struct Table {
        children: BTreeMap<i32, Vec<Handle>>,
        members: Vec<Handle>,
        partial_members: bool,
        current_groups: BTreeMap<i32, i32>,
        gone: BTreeSet<i32>,
        stopped: BTreeSet<i32>,
        killed: Vec<i32>,
        resumed_groups: Vec<i32>,
        effects: Rc<RefCell<Vec<(&'static str, i32)>>>,
        fail: Option<(&'static str, i32)>,
        clock: tick::ClockControl,
        stop_advance: Duration,
        cancelled: Rc<Cell<bool>>,
        cancel_on: Option<(&'static str, i32)>,
        panic_on: Option<(&'static str, i32)>,
        calls: RefCell<Vec<(&'static str, i32)>>,
        listed_children: BTreeSet<i32>,
    }

    impl Default for Table {
        fn default() -> Self {
            Self {
                children: BTreeMap::new(),
                members: Vec::new(),
                partial_members: false,
                current_groups: BTreeMap::new(),
                gone: BTreeSet::new(),
                stopped: BTreeSet::new(),
                killed: Vec::new(),
                resumed_groups: Vec::new(),
                effects: Rc::default(),
                fail: None,
                clock: tick::ClockControl::new(),
                stop_advance: Duration::ZERO,
                cancelled: Rc::default(),
                cancel_on: None,
                panic_on: None,
                calls: RefCell::default(),
                listed_children: BTreeSet::new(),
            }
        }
    }

    impl Table {
        fn operation(&self, name: &'static str, id: i32) -> io::Result<()> {
            assert!(
                !self.cancelled.get() || matches!(name, "kill" | "resume" | "resume_group"),
                "no new {name} work after cancellation"
            );
            self.calls.borrow_mut().push((name, id));
            if self.cancel_on == Some((name, id)) {
                self.cancelled.set(true);
            }
            assert_ne!(self.panic_on, Some((name, id)), "controlled retained-cleanup unwind");
            if self.fail == Some((name, id)) {
                Err(io::Error::other(format!("{name} failed for {id}")))
            } else {
                Ok(())
            }
        }
    }

    impl Processes for Table {
        type Handle = Handle;

        fn now(&self) -> Instant {
            self.clock.to_simple_clock().instant()
        }

        fn interrupted(&self) -> bool {
            self.cancelled.get()
        }

        fn id(handle: &Handle) -> i32 {
            handle.0
        }

        fn parent(handle: &Handle) -> i32 {
            handle.2
        }

        fn group(&mut self, handle: &Handle) -> io::Result<Option<i32>> {
            self.operation("group", handle.0)?;
            Ok((!self.gone.contains(&handle.0)).then(|| self.current_groups.get(&handle.0).copied().unwrap_or(handle.1)))
        }

        fn members(&mut self, group: i32) -> (Vec<Handle>, io::Result<()>) {
            match self.operation("members", group) {
                Ok(()) => (self.members.clone(), Ok(())),
                Err(cause) if self.partial_members => (self.members.clone(), Err(cause)),
                Err(cause) => (Vec::new(), Err(cause)),
            }
        }

        fn children(&mut self, parent: &Handle) -> (Vec<Handle>, io::Result<()>) {
            assert!(
                self.listed_children.insert(parent.0),
                "each retained parent is discovered only once"
            );
            assert!(self.stopped.contains(&parent.0), "discover only below a confirmed stopped parent");
            (
                self.children.get(&parent.0).cloned().unwrap_or_default(),
                self.operation("children", parent.0),
            )
        }

        fn stop_group(&mut self, group: i32) -> io::Result<()> {
            self.operation("stop_group", group)
        }

        fn resume_group(&mut self, group: i32) -> io::Result<()> {
            self.operation("resume_group", group)?;
            self.resumed_groups.push(group);
            Ok(())
        }

        fn signal(&mut self, process: &Handle, signal: Signal) -> io::Result<()> {
            match signal {
                Signal::Stop => {
                    self.operation("stop", process.0)?;
                    self.clock.advance(self.stop_advance);
                    let _ = self.stopped.insert(process.0);
                }
                Signal::Kill => {
                    self.effects.borrow_mut().push(("kill", process.0));
                    self.operation("kill", process.0)?;
                    let _ = self.stopped.remove(&process.0);
                    self.killed.push(process.0);
                }
                Signal::Resume => {
                    self.operation("resume", process.0)?;
                    let _ = self.stopped.remove(&process.0);
                }
            }
            Ok(())
        }

        fn stopped(&mut self, process: &Handle) -> io::Result<()> {
            self.operation("stopped", process.0)
        }

        fn exited(&mut self, process: &Handle) -> io::Result<()> {
            self.effects.borrow_mut().push(("exited", process.0));
            self.operation("exited", process.0)
        }
    }

    fn nextest() -> Table {
        Table {
            members: vec![Handle(10, 10, 5)],
            children: BTreeMap::from([(10, vec![Handle(20, 20, 10), Handle(30, 5, 10)]), (20, vec![Handle(21, 20, 20)])]),
            ..Table::default()
        }
    }

    #[test]
    fn linux_unsealed_sweep_ends_children_before_parents_and_confirms_group_exit() {
        let mut table = nextest();
        let group_killed = std::cell::Cell::new(false);
        let effects = Rc::clone(&table.effects);
        sweep_with(&mut table, 10, || {
            group_killed.set(true);
            effects.borrow_mut().push(("kill_group", 10));
            Ok(())
        })
        .unwrap();
        assert_eq!(table.killed, [21, 30, 20]);
        assert!(group_killed.get());
        assert!(table.resumed_groups.is_empty(), "successful cleanup needs no resume");
        assert_eq!(
            *effects.borrow(),
            [
                ("kill", 21),
                ("exited", 21),
                ("kill", 30),
                ("exited", 30),
                ("kill", 20),
                ("exited", 20),
                ("kill_group", 10),
                ("exited", 10),
            ],
            "confirm each escaped exit before group cleanup, then confirm the owned group's exit"
        );

        let mut rejoined = Table {
            members: vec![Handle(22, 10, 20), Handle(10, 10, 5)],
            children: BTreeMap::from([(10, vec![Handle(20, 20, 10)]), (22, vec![Handle(23, 23, 22)])]),
            ..Table::default()
        };
        sweep_with(&mut rejoined, 10, || Ok(())).unwrap();
        assert_eq!(
            rejoined.killed,
            [23, 20],
            "a rejoined member cannot reverse its escaped ancestors' kill order"
        );

        let mut moved = Table {
            members: vec![Handle(10, 10, 5), Handle(20, 10, 10)],
            current_groups: BTreeMap::from([(20, 20)]),
            ..Table::default()
        };
        sweep_with(&mut moved, 10, || Ok(())).unwrap();
        assert_eq!(
            moved.killed,
            [20],
            "membership must be read after stopping, not cached during discovery"
        );

        let mut gone = Table {
            gone: BTreeSet::from([20]),
            ..nextest()
        };
        sweep_with(&mut gone, 10, || Ok(())).unwrap();
        assert_eq!(gone.killed, [21, 30], "an exited identity needs no individual signal");
    }

    #[test]
    fn linux_unsealed_failures_still_clean_known_tasks_and_resume_after_errors() {
        for failure in [
            ("stop_group", 10),
            ("members", 10),
            ("stop", 20),
            ("stopped", 20),
            ("children", 20),
            ("group", 20),
            ("kill", 20),
            ("exited", 20),
            ("exited", 10),
        ] {
            let mut table = Table {
                fail: Some(failure),
                ..nextest()
            };
            let group_killed = std::cell::Cell::new(false);
            let error = sweep_with(&mut table, 10, || {
                group_killed.set(true);
                Ok(())
            })
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Other);
            assert_eq!(error.to_string(), format!("{} failed for {}", failure.0, failure.1));
            assert!(group_killed.get(), "{failure:?}: original group cleanup must still run");
            assert_eq!(table.resumed_groups, [10], "{failure:?}: resume only the owned group");
            assert!(table.stopped.is_empty(), "{failure:?}: no known task may remain suspended");
            if failure.0 != "members" {
                assert!(table.killed.contains(&30), "{failure:?}: continue other discovered subtrees");
            }
            if matches!(failure.0, "stop" | "stopped") {
                assert!(table.killed.contains(&20), "{failure:?}: still kill the known descendant");
            }
        }
    }

    #[test]
    fn linux_unsealed_group_kill_failure_and_unwind_resume_suspended_members() {
        let mut table = nextest();
        let error = sweep_with(&mut table, 10, || Err(io::Error::other("group kill failed"))).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert_eq!(error.to_string(), "group kill failed");
        assert!(table.stopped.is_empty());
        assert_eq!(table.resumed_groups, [10]);

        let mut table = Table {
            fail: Some(("members", 10)),
            ..nextest()
        };
        let error = sweep_with(&mut table, 10, || Err(io::Error::other("group kill failed"))).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert_eq!(error.to_string(), "members failed for 10; cleanup also failed: group kill failed");
        assert!(table.stopped.is_empty());
        assert_eq!(table.resumed_groups, [10], "failed discovery leaves only the owned group to resume");

        let mut table = nextest();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _result = sweep_with(&mut table, 10, || panic!("injected group-kill panic"));
        }));
        assert!(panicked.is_err());
        assert!(table.stopped.is_empty(), "unwinding must also resume owned stopped members");
        assert_eq!(table.resumed_groups, [10]);
    }

    #[test]
    fn linux_unsealed_discovery_limits_still_clean_and_resume_known_members() {
        let mut delayed = Table {
            members: vec![Handle(10, 10, 5)],
            stop_advance: OBSERVATION_BUDGET,
            ..Table::default()
        };
        let group_killed = std::cell::Cell::new(false);
        let error = sweep_with(&mut delayed, 10, || {
            group_killed.set(true);
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(group_killed.get());
        assert!(delayed.stopped.is_empty());
        assert_eq!(delayed.resumed_groups, [10]);

        let mut cyclic = Table {
            members: vec![Handle(10, 10, 20)],
            children: BTreeMap::from([(10, vec![Handle(20, 20, 10)])]),
            ..Table::default()
        };
        let error = sweep_with(&mut cyclic, 10, || Ok(())).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            error.to_string(),
            "cyclic cleanup parentage; cleanup also failed: cyclic cleanup parentage"
        );
        assert_eq!(cyclic.killed, [20]);
        assert!(cyclic.stopped.is_empty());
        assert_eq!(cyclic.resumed_groups, [10]);
    }

    #[test]
    fn linux_unsealed_observation_waits_only_until_the_controlled_deadline() {
        let control = tick::ClockControl::new();
        let clock = control.to_simple_clock();
        let mut observations = [Ok(false), Ok(true)].into_iter();
        wait_with(
            20,
            "stop",
            || observations.next().expect("only the scripted observations are needed"),
            || clock.instant(),
            || control.advance(OBSERVATION_PAUSE),
            &|| false,
        )
        .unwrap();
        assert!(observations.next().is_none());

        let mut observations = [Ok(false), Ok(false)].into_iter();
        let error = wait_with(
            20,
            "exit",
            || observations.next().expect("deadline expiry must precede an additional poll"),
            || clock.instant(),
            || control.advance(OBSERVATION_BUDGET),
            &|| false,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(error.to_string(), "process 20 did not exit during cleanup");
        assert!(observations.next().is_none());
        let error = wait_with(
            20,
            "stop",
            || Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            || clock.instant(),
            || panic!("a failed observation must not pause"),
            &|| false,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            Native { cancelled: &|| false }.resume_group(1).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn linux_unsealed_partial_discovery_still_ends_retained_descendants() {
        for listing in ["children", "members"] {
            let mut table = Table {
                fail: Some((listing, 10)),
                partial_members: true,
                ..nextest()
            };
            let effects = Rc::clone(&table.effects);
            let error = sweep_with(&mut table, 10, || {
                effects.borrow_mut().push(("kill_group", 10));
                Ok(())
            })
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Other);
            assert_eq!(error.to_string(), format!("{listing} failed for 10"));
            assert_eq!(
                table.killed,
                [21, 30, 20],
                "a {listing} listing failure cannot discard known escaped identities"
            );
            assert_eq!(
                *effects.borrow(),
                [
                    ("kill", 21),
                    ("exited", 21),
                    ("kill", 30),
                    ("exited", 30),
                    ("kill", 20),
                    ("exited", 20),
                    ("kill_group", 10),
                    ("exited", 10),
                ]
            );
            assert_eq!(table.resumed_groups, [10]);
            assert!(table.stopped.is_empty());
        }
    }

    #[test]
    fn linux_unsealed_cancellation_drains_known_handles_without_discovery_or_polling() {
        for cancel_on in [
            ("stop_group", 10),
            ("members", 10),
            ("stop", 10),
            ("stopped", 10),
            ("children", 10),
            ("stop", 20),
            ("stopped", 20),
            ("group", 10),
            ("group", 21),
            ("kill", 21),
            ("kill", 20),
            ("exited", 21),
            ("exited", 10),
        ] {
            let mut table = Table {
                cancel_on: Some(cancel_on),
                ..nextest()
            };
            let group_kills = Cell::new(0);
            let cause = sweep_with(&mut table, 10, || {
                group_kills.set(group_kills.get() + 1);
                Ok(())
            })
            .unwrap_err();
            assert_eq!(cause.kind(), io::ErrorKind::Interrupted, "{cancel_on:?}");
            assert_eq!(group_kills.get(), 1);
            assert_eq!(table.resumed_groups, [10]);
            assert!(table.stopped.is_empty());
            if matches!(cancel_on.0, "children" | "group" | "exited") || cancel_on.1 == 20 {
                assert!(table.killed.contains(&20), "retain every returned owned identity before draining");
                assert!(
                    table.killed.contains(&30),
                    "a sibling returned in the same scan must not be discarded"
                );
            }
        }

        let mut table = nextest();
        table.cancelled.set(true);
        let group_kills = Cell::new(0);
        let cause = sweep_with(&mut table, 10, || {
            group_kills.set(group_kills.get() + 1);
            Ok(())
        })
        .unwrap_err();
        assert_eq!(cause.kind(), io::ErrorKind::Interrupted);
        assert_eq!(group_kills.get(), 1);
        assert_eq!(*table.calls.borrow(), [("resume_group", 10)]);

        let mut table = Table {
            cancel_on: Some(("stop_group", 10)),
            fail: Some(("stop_group", 10)),
            ..nextest()
        };
        let cause = sweep_with(&mut table, 10, || Ok(())).unwrap_err();
        assert_eq!(
            cause.kind(),
            io::ErrorKind::Other,
            "cancellation must retain an earlier cleanup failure"
        );
        assert_eq!(
            cause.to_string(),
            "stop_group failed for 10; cleanup also failed: operation interrupted"
        );
        assert_eq!(*table.calls.borrow(), [("stop_group", 10), ("resume_group", 10)]);
    }

    #[test]
    fn linux_unsealed_cancellation_and_unwind_finish_effects_before_owner_release() {
        struct Owner<'a>(&'a Cell<bool>);
        impl Drop for Owner<'_> {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }
        for unwind in [false, true] {
            let mut table = Table {
                cancel_on: (!unwind).then_some(("stop", 20)),
                panic_on: unwind.then_some(("stopped", 20)),
                fail: Some(("kill", 20)),
                ..nextest()
            };
            let released = Cell::new(false);
            let group_kills = Cell::new(0);
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _owner = Owner(&released);
                let result = sweep_with(&mut table, 10, || {
                    assert!(!released.get(), "retained effects must precede owner release");
                    group_kills.set(group_kills.get() + 1);
                    Ok(())
                });
                assert!(!released.get());
                result
            }));
            if unwind {
                assert!(outcome.is_err());
            } else {
                let cause = outcome.unwrap().unwrap_err();
                assert_eq!(cause.kind(), io::ErrorKind::Interrupted);
                assert_eq!(cause.to_string(), "operation interrupted; cleanup also failed: kill failed for 20");
            }
            assert!(released.get());
            assert_eq!(group_kills.get(), 1);
            assert!(table.stopped.is_empty(), "failed kill must still attempt retained resume");
            assert_eq!(table.resumed_groups, [10]);
        }
    }

    #[test]
    fn linux_unsealed_observation_cancellation_never_sleeps_or_starts_another_poll() {
        let control = tick::ClockControl::new();
        let clock = control.to_simple_clock();
        let cancelled = Cell::new(true);
        let polls = Cell::new(0);
        let observe = || {
            polls.set(polls.get() + 1);
            cancelled.set(true);
            Ok(false)
        };
        let cause = wait_with(
            20,
            "stop",
            observe,
            || clock.instant(),
            || panic!("cancelled wait must not pause"),
            &|| cancelled.get(),
        )
        .unwrap_err();
        assert_eq!(cause.kind(), io::ErrorKind::Interrupted);
        assert_eq!(polls.get(), 0);
        cancelled.set(false);
        let cause = wait_with(
            20,
            "stop",
            observe,
            || clock.instant(),
            || panic!("cancelled wait must not pause"),
            &|| cancelled.get(),
        )
        .unwrap_err();
        assert_eq!(cause.kind(), io::ErrorKind::Interrupted);
        assert_eq!(polls.get(), 1);
    }
}
