// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Cases that touch neither the filesystem nor child processes, so they also run under Miri.

use std::path::Path;

use super::{rustdoc_in_sysroot, suite_counts};

#[test]
fn rustdoc_suites_reject_invalid_events_and_unfinished_compile_only_runs() {
    let start = r#"{"type":"suite","event":"started","test_count":1}"#;
    let started = r#"{"type":"test","event":"started","name":"src/lib.rs - sample (line 1)"}"#;
    let ended = r#"{"type":"test","event":"ok","name":"src/lib.rs - sample (line 1)"}"#;
    let finish = r#"{"type":"suite","event":"ok","passed":1,"failed":0,"ignored":0,"measured":0,"filtered_out":0}"#;
    for (events, expected) in [
        (
            vec![start, started, r#" { "type" : "test", "event":"ok","#, ended, finish],
            "invalid rustdoc test event",
        ),
        (
            vec![r#"{"type":"suite","event":"started"}"#, start, started, ended, finish],
            "invalid rustdoc test count at suite start",
        ),
        (vec![finish, start], "unexpected rustdoc test event"),
        (
            vec![r#"{"type":"progress","event":"started"}"#, start, started, ended, finish],
            "unexpected rustdoc test event",
        ),
        (vec![start, r#"{"type":"test"}"#], "unexpected rustdoc test event"),
        (
            vec![start, r#"{"type":"suite","event":"ok","passed":false}"#],
            "invalid rustdoc test counts",
        ),
        (vec![start, r#"{"type":"test","event":"started"}"#], "missing its name"),
        (vec![start, ended, finish], "incomplete or duplicated"),
        (vec![start, started, started, ended, finish], "incomplete or duplicated"),
        (
            vec![start, started, r#"{"type":"test","event":"failed","name":"fixture"}"#],
            "unexpected rustdoc test event",
        ),
        (
            vec![start, started, ended, r#"{"type":"progress"}"#, "{macro noise"],
            "did not report complete",
        ),
        (vec![start, started, finish], "inconsistent rustdoc test coverage"),
    ] {
        let error = suite_counts(events.join("\n").as_bytes()).err().unwrap();
        assert!(error.to_string().contains(expected), "{error}");
    }
    let complete = [
        "",
        "{macro extraction",
        start,
        r#"{"nested":{"type":"test","event":"ok"}}"#,
        started,
        r#"["suite","started"]"#,
        "macro progress",
        r#"{"type":"progress"}"#,
        ended,
        finish,
    ]
    .join("\r\n");
    let (listed, suite) = suite_counts(complete.as_bytes()).unwrap();
    assert_eq!((listed, suite.passed, suite.ignored), (1, 1, 0));
}

#[test]
fn rustdoc_is_found_in_a_nonempty_sysroot() {
    let failed = rustdoc_in_sysroot(false, b"", b"no toolchain").expect_err("a failed rustc invocation is an error");
    assert!(failed.to_string().contains("no toolchain"), "unexpected error: {failed}");
    rustdoc_in_sysroot(true, b"  \n", b"").expect_err("an empty sysroot is an error");
    assert_eq!(
        rustdoc_in_sysroot(true, b"toolchain\n", b"").expect("a sysroot is valid"),
        Path::new("toolchain")
            .join("bin")
            .join(format!("rustdoc{}", std::env::consts::EXE_SUFFIX))
            .into_os_string()
    );
}

#[test]
fn rustdoc_suites_accept_events_only_in_their_place() {
    let start = r#"{"type":"suite","event":"started","test_count":1}"#;
    let started = r#"{"type":"test","event":"started","name":"src/lib.rs - sample (line 1)"}"#;
    let ended = r#"{"type":"test","event":"ok","name":"src/lib.rs - sample (line 1)"}"#;
    let finish = r#"{"type":"suite","event":"ok","passed":1,"failed":0,"ignored":0,"measured":0,"filtered_out":0}"#;
    for events in [
        vec![start, start, started, ended, finish],
        vec![finish],
        vec![start, started, ended, finish, finish],
        vec![started, start, ended, finish],
        vec![start, started, ended, finish, started],
    ] {
        let error = suite_counts(events.join("\n").as_bytes()).err().unwrap();
        assert!(error.to_string().contains("unexpected rustdoc test event"), "{events:?}: {error}");
    }
    let error = suite_counts(b"\xff").err().unwrap();
    assert!(error.to_string().contains("invalid rustdoc test results encoding"), "{error}");
}

#[test]
fn rustdoc_suites_must_account_for_every_listed_doctest() {
    let suite = |listed: usize, run: usize, counts: &str| {
        let mut events = vec![format!(r#"{{"type":"suite","event":"started","test_count":{listed}}}"#)];
        for index in 0..run {
            events.push(format!(r#"{{"type":"test","event":"started","name":"t{index}"}}"#));
            events.push(format!(r#"{{"type":"test","event":"ok","name":"t{index}"}}"#));
        }
        events.push(format!(r#"{{"type":"suite","event":"ok",{counts}}}"#));
        events.join("\n")
    };
    let counts = |passed: usize, failed: usize, ignored: usize, measured: usize, filtered_out: usize| {
        format!(r#""passed":{passed},"failed":{failed},"ignored":{ignored},"measured":{measured},"filtered_out":{filtered_out}"#)
    };
    for results in [
        suite(2, 1, &counts(1, 0, 1, 0, 0)),
        suite(1, 1, &counts(0, 0, 0, 0, 0)),
        suite(1, 1, &counts(1, 1, 0, 0, 0)),
        suite(1, 1, &counts(1, 0, 0, 1, 0)),
        suite(1, 1, &counts(1, 0, 0, 0, 1)),
    ] {
        let error = suite_counts(results.as_bytes()).err().unwrap();
        assert!(
            error.to_string().contains("inconsistent rustdoc test coverage"),
            "{results}: {error}"
        );
    }
    let (listed, suite) = suite_counts(suite(2, 2, &counts(1, 0, 1, 0, 0)).as_bytes()).unwrap();
    assert_eq!((listed, suite.passed, suite.ignored), (2, 1, 1));
}
