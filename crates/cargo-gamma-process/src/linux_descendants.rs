// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Best-effort unsealed cleanup, including nextest's separate process groups.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};
use std::{io, thread};

use cargo_gamma_unsafe::group;
use cargo_gamma_unsafe::process::Process;

// These bound failed suspension/exit observations, not test execution. Ordinary SIGSTOP/SIGKILL
// completes promptly; a task stuck in the kernel must fail cleanup rather than release capacity.
const OBSERVATION_BUDGET: Duration = Duration::from_secs(2);
const OBSERVATION_PAUSE: Duration = Duration::from_millis(1);

trait Processes {
    type Handle;

    fn id(handle: &Self::Handle) -> i32;
    fn parent(handle: &Self::Handle) -> i32;
    fn group(&mut self, handle: &Self::Handle) -> io::Result<Option<i32>>;
    fn members(&mut self, group: i32) -> io::Result<Vec<Self::Handle>>;
    fn children(&mut self, parent: &Self::Handle) -> io::Result<Vec<Self::Handle>>;
    fn stop_group(&mut self, group: i32) -> io::Result<()>;
    fn resume_group(&mut self, group: i32) -> io::Result<()>;
    fn stop(&mut self, process: &Self::Handle) -> io::Result<()>;
    fn stopped(&mut self, process: &Self::Handle) -> io::Result<()>;
    fn kill(&mut self, process: &Self::Handle) -> io::Result<()>;
    fn exited(&mut self, process: &Self::Handle) -> io::Result<()>;
    fn resume(&mut self, process: &Self::Handle) -> io::Result<()>;
}

struct Native;

impl Processes for Native {
    type Handle = Process;

    fn id(handle: &Process) -> i32 {
        handle.id()
    }

    fn parent(handle: &Process) -> i32 {
        handle.parent()
    }

    fn group(&mut self, handle: &Process) -> io::Result<Option<i32>> {
        handle.group()
    }

    fn members(&mut self, group: i32) -> io::Result<Vec<Process>> {
        Process::members(group)
    }

    fn children(&mut self, parent: &Process) -> io::Result<Vec<Process>> {
        parent.children()
    }

    fn stop_group(&mut self, group: i32) -> io::Result<()> {
        group::stop(group)
    }

    fn resume_group(&mut self, group: i32) -> io::Result<()> {
        group::resume(group)
    }

    fn stop(&mut self, process: &Process) -> io::Result<()> {
        process.stop()
    }

    fn stopped(&mut self, process: &Process) -> io::Result<()> {
        wait(process.id(), "stop", || process.threads_stopped())
    }

    fn kill(&mut self, process: &Process) -> io::Result<()> {
        process.kill()
    }

    fn exited(&mut self, process: &Process) -> io::Result<()> {
        wait(process.id(), "exit", || process.threads_exited())
    }

    fn resume(&mut self, process: &Process) -> io::Result<()> {
        process.resume()
    }
}

fn wait(id: i32, state: &str, mut observed: impl FnMut() -> io::Result<bool>) -> io::Result<()> {
    let deadline = Instant::now() + OBSERVATION_BUDGET;
    while !observed()? {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("process {id} did not {state} during cleanup"),
            ));
        }
        thread::sleep(OBSERVATION_PAUSE);
    }
    Ok(())
}

struct Node<H> {
    handle: H,
    stopped: bool,
}

struct Sweep<'a, P: Processes> {
    processes: &'a mut P,
    group: i32,
    tree: Vec<Node<P::Handle>>,
    resume_on_drop: bool,
}

impl<P: Processes> Sweep<'_, P> {
    fn freeze(&mut self, handle: P::Handle, result: &mut io::Result<()>) {
        // Retain the identity before any fallible action so even an interrupted stop can unwind.
        self.tree.push(Node { handle, stopped: false });
        let node = self.tree.last_mut().expect("the preceding push added this identity");
        let stopped = self
            .processes
            .stop(&node.handle)
            .and_then(|()| self.processes.stopped(&node.handle));
        node.stopped = stopped.is_ok();
        retain_error(result, stopped);
    }

    fn resume(&mut self) -> io::Result<()> {
        let mut result = Ok(());
        for node in self.tree.iter().rev() {
            retain_error(&mut result, self.processes.resume(&node.handle));
        }
        retain_error(&mut result, self.processes.resume_group(self.group));
        result
    }
}

impl<P: Processes> Drop for Sweep<'_, P> {
    fn drop(&mut self) {
        if self.resume_on_drop {
            // Explicit completion reports resume errors; unwinding can only attempt best effort.
            let _resumed = self.resume();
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
/// every known cleanup and the caller's group kill. Failed cleanup resumes known stopped tasks.
pub(crate) fn sweep(group: i32, kill_group: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    sweep_with(&mut Native, group, kill_group)
}

fn sweep_with<P: Processes>(processes: &mut P, group: i32, kill_group: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let mut sweep = Sweep {
        processes,
        group,
        tree: Vec::new(),
        resume_on_drop: true,
    };
    let mut result = sweep.processes.stop_group(group);
    let mut seen = BTreeSet::new();
    let deadline = Instant::now() + OBSERVATION_BUDGET;
    loop {
        let members = match sweep.processes.members(group) {
            Ok(members) => members,
            Err(cause) => {
                retain_error(&mut result, Err(cause));
                break;
            }
        };
        let mut added = false;
        for handle in members {
            if seen.insert(P::id(&handle)) {
                sweep.freeze(handle, &mut result);
                added = true;
            }
        }
        if !added {
            break;
        }
        if Instant::now() >= deadline {
            retain_error(
                &mut result,
                Err(io::Error::new(io::ErrorKind::TimedOut, "the cleanup group did not stop growing")),
            );
            break;
        }
    }

    let mut next = 0;
    while next < sweep.tree.len() {
        let node = &sweep.tree[next];
        if node.stopped {
            match sweep.processes.children(&node.handle) {
                Ok(children) => {
                    for child in children {
                        if seen.insert(P::id(&child)) {
                            sweep.freeze(child, &mut result);
                        }
                    }
                }
                Err(cause) => retain_error(&mut result, Err(cause)),
            }
        }
        next += 1;
    }
    // A descendant can rejoin the original group and therefore be discovered as an initial
    // member, before its escaped ancestor. Order by retained parentage, not discovery order.
    let parents: BTreeMap<_, _> = sweep
        .tree
        .iter()
        .map(|node| (P::id(&node.handle), P::parent(&node.handle)))
        .collect();
    let mut ordered = Vec::new();
    for node in &sweep.tree {
        let mut depth = 0;
        let mut parent = P::parent(&node.handle);
        while let Some(ancestor) = parents.get(&parent) {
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
            Ok(Some(current)) => current != group,
            Ok(None) => false,
            Err(cause) => {
                retain_error(&mut result, Err(cause));
                // Ownership is already established; still try identity-bound cleanup.
                true
            }
        };
        ordered.push((depth, node, escaped));
    }
    ordered.sort_by_key(|(depth, _node, _escaped)| *depth);
    for (_depth, node, _escaped) in ordered.iter().rev().filter(|(_depth, _node, escaped)| *escaped) {
        let killed = sweep.processes.kill(&node.handle);
        retain_error(&mut result, killed);
        retain_error(&mut result, sweep.processes.exited(&node.handle));
    }
    retain_error(&mut result, kill_group());
    for (_depth, node, _escaped) in ordered.iter().filter(|(_depth, _node, escaped)| !escaped) {
        retain_error(&mut result, sweep.processes.exited(&node.handle));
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
    use super::*;

    #[derive(Clone)]
    struct Handle(i32, i32, i32);

    #[derive(Default)]
    struct Table {
        children: BTreeMap<i32, Vec<Handle>>,
        members: Vec<Handle>,
        current_groups: BTreeMap<i32, i32>,
        gone: BTreeSet<i32>,
        stopped: BTreeSet<i32>,
        killed: Vec<i32>,
        resumed_group: bool,
        fail: Option<(&'static str, i32)>,
        stop_delay: Duration,
    }

    impl Table {
        fn operation(&self, name: &'static str, id: i32) -> io::Result<()> {
            if self.fail == Some((name, id)) {
                Err(io::Error::other(format!("{name} failed for {id}")))
            } else {
                Ok(())
            }
        }
    }

    impl Processes for Table {
        type Handle = Handle;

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

        fn members(&mut self, group: i32) -> io::Result<Vec<Handle>> {
            self.operation("members", group)?;
            Ok(self.members.clone())
        }

        fn children(&mut self, parent: &Handle) -> io::Result<Vec<Handle>> {
            assert!(self.stopped.contains(&parent.0), "discover only below a confirmed stopped parent");
            self.operation("children", parent.0)?;
            Ok(self.children.get(&parent.0).cloned().unwrap_or_default())
        }

        fn stop_group(&mut self, group: i32) -> io::Result<()> {
            self.operation("stop_group", group)
        }

        fn resume_group(&mut self, _group: i32) -> io::Result<()> {
            self.resumed_group = true;
            Ok(())
        }

        fn stop(&mut self, process: &Handle) -> io::Result<()> {
            self.operation("stop", process.0)?;
            thread::sleep(self.stop_delay);
            let _ = self.stopped.insert(process.0);
            Ok(())
        }

        fn stopped(&mut self, process: &Handle) -> io::Result<()> {
            self.operation("stopped", process.0)
        }

        fn kill(&mut self, process: &Handle) -> io::Result<()> {
            self.operation("kill", process.0)?;
            let _ = self.stopped.remove(&process.0);
            self.killed.push(process.0);
            Ok(())
        }

        fn exited(&mut self, process: &Handle) -> io::Result<()> {
            self.operation("exited", process.0)
        }

        fn resume(&mut self, process: &Handle) -> io::Result<()> {
            let _ = self.stopped.remove(&process.0);
            Ok(())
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
        sweep_with(&mut table, 10, || {
            group_killed.set(true);
            Ok(())
        })
        .unwrap();
        assert_eq!(table.killed, [21, 30, 20]);
        assert!(group_killed.get());
        assert!(!table.resumed_group, "successful cleanup needs no resume");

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
            assert!(error.to_string().contains(failure.0), "{failure:?}: {error}");
            assert!(group_killed.get(), "{failure:?}: original group cleanup must still run");
            assert!(table.resumed_group, "{failure:?}: failed cleanup must resume the group");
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
        assert!(error.to_string().contains("group kill failed"));
        assert!(table.stopped.is_empty());
        assert!(table.resumed_group);

        let mut table = nextest();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _result = sweep_with(&mut table, 10, || panic!("injected group-kill panic"));
        }));
        assert!(panicked.is_err());
        assert!(table.stopped.is_empty(), "unwinding must also resume owned stopped members");
        assert!(table.resumed_group);
    }

    #[test]
    fn linux_unsealed_discovery_limits_still_clean_and_resume_known_members() {
        let mut delayed = Table {
            members: vec![Handle(10, 10, 5)],
            stop_delay: OBSERVATION_BUDGET,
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
        assert!(delayed.resumed_group);

        let mut cyclic = Table {
            members: vec![Handle(10, 10, 20)],
            children: BTreeMap::from([(10, vec![Handle(20, 20, 10)])]),
            ..Table::default()
        };
        let error = sweep_with(&mut cyclic, 10, || Ok(())).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("cyclic cleanup parentage"));
        assert_eq!(cyclic.killed, [20]);
        assert!(cyclic.stopped.is_empty());
        assert!(cyclic.resumed_group);
    }

    #[cfg(not(miri))]
    #[test]
    fn linux_unsealed_native_kill_failure_reports_timeout_and_resumes_the_process() {
        use std::os::unix::process::CommandExt as _;
        use std::process::{Child, Command};

        struct Guard(Child);

        impl Drop for Guard {
            fn drop(&mut self) {
                let _killed = self.0.kill();
                let _reaped = self.0.wait();
            }
        }

        let child = Guard(
            Command::new(crate::testing::helper_binary_path().as_std_path())
                .arg(crate::testing::directive("sleep:30000"))
                .process_group(0)
                .spawn()
                .unwrap(),
        );
        let process = Process::open(i32::try_from(child.0.id()).unwrap()).unwrap();
        let error = sweep(process.id(), || Err(io::Error::other("injected group kill failure"))).unwrap_err();
        assert!(error.to_string().contains("injected group kill failure"));
        assert!(error.to_string().contains("did not exit during cleanup"));
        wait(process.id(), "resume", || Ok(!process.threads_stopped()?)).unwrap();
        assert!(
            !process.threads_exited().unwrap(),
            "failed cleanup must not strand a stopped live process"
        );
    }
}
