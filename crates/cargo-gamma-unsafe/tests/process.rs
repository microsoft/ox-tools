// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(target_os = "linux")]
#![cfg(not(miri))]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

//! Native lifetime checks for identity-bound Linux process handles.

use std::process::{Child, Command};
use std::time::{Duration, Instant};

use cargo_gamma_unsafe::process::Process;

struct Guard(Child);

impl Drop for Guard {
    fn drop(&mut self) {
        let _killed = self.0.kill();
        let _reaped = self.0.wait();
    }
}

fn sleeper() -> Guard {
    Guard(Command::new("sleep").arg("30").spawn().expect("a bounded helper"))
}

fn until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(Instant::now() < deadline, "the native process state never became ready");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn linux_process_handle_stops_resumes_and_kills_only_its_retained_identity() {
    let mut child = sleeper();
    let mut sentinel = sleeper();
    let process = Process::open(i32::try_from(child.0.id()).unwrap()).unwrap();
    process.stop().unwrap();
    until(|| process.threads_stopped().unwrap());
    assert!(!process.threads_exited().unwrap(), "stopped does not mean exited");
    process.resume().unwrap();
    until(|| !process.threads_stopped().unwrap());
    process.kill().unwrap();
    until(|| process.threads_exited().unwrap());
    assert!(!child.0.wait().unwrap().success());

    let mut replacement = sleeper();
    assert!(Process::open(process.id()).is_err(), "the original numeric entry has been reaped");
    process.stop().unwrap();
    process.resume().unwrap();
    process.kill().unwrap();
    assert!(process.threads_exited().unwrap(), "a dead retained object stays dead");
    assert!(sentinel.0.try_wait().unwrap().is_none());
    assert!(
        replacement.0.try_wait().unwrap().is_none(),
        "stale operations cannot reach a new process"
    );
}
