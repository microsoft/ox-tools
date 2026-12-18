// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output};

use serde_json::{Value, json};

use super::{
    CAPTURE_VAR, Compilation, DoctestSteps, INNER_RUSTDOC_VAR, RUSTDOC_WRAPPER_VAR, collect_with, complete_shim, doctest_command,
    rustdoc_in_sysroot, rustdoc_with, selected_cargo, selected_rustc, selected_rustdoc_with, stable_diagnostic_args, tool_or_default,
};
use crate::edges::{Applicability, Declaration, Job, Kind, Observation, Phase, PlatformContext, Platforms, Target, Variant};
use crate::plan::{Artifact, Packages};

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
        let error = super::suite_counts(events.join("\n").as_bytes()).err().unwrap();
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
    let (listed, suite) = super::suite_counts(complete.as_bytes()).unwrap();
    assert_eq!((listed, suite.passed, suite.ignored), (1, 1, 0));
}

#[test]
fn rustdoc_capture_reader_validates_external_file_names_and_completion_identity() {
    use std::fs;

    let scope = tempfile::tempdir().unwrap();
    let root = scope.path();
    let failure = || super::rustdoc_results(root).err().unwrap().to_string();
    assert!(failure().contains("missing rustdoc completion"));
    let results = concat!(
        "{\"type\":\"suite\",\"event\":\"started\",\"test_count\":0}\n",
        "{\"type\":\"suite\",\"event\":\"ok\",\"passed\":0,\"failed\":0,\"ignored\":0,\"measured\":0,\"filtered_out\":0}\n",
    );
    fs::write(root.join("rustdoc-completed"), results).unwrap();
    assert!(failure().contains("missing rustdoc start"));
    fs::write(root.join("rustdoc-start"), "").unwrap();
    let path = root.join("done-start-case");
    fs::create_dir(&path).unwrap();
    assert!(failure().contains("cannot read doctest capture"));
    fs::remove_dir(&path).unwrap();
    fs::write(&path, "invalid json").unwrap();
    assert!(failure().contains("invalid doctest compiler completion"));
    fs::write(&path, r#"{"id":"start-unrelated","cwd":".","args":[],"unused":[],"success":true}"#).unwrap();
    assert!(failure().contains("mislabeled doctest compiler completion"));
    fs::remove_file(&path).unwrap();
    for (name, expected) in [
        ("unrelated", "unexpected doctest record"),
        ("start-unpaired", "incomplete doctest compiler capture"),
    ] {
        let path = root.join(name);
        fs::write(&path, "").unwrap();
        assert!(failure().contains(expected));
        fs::remove_file(&path).unwrap();
    }
    #[cfg(any(unix, windows))]
    {
        #[cfg(unix)]
        let name = {
            use std::os::unix::ffi::OsStringExt as _;
            std::ffi::OsString::from_vec(b"start-\xff".to_vec())
        };
        #[cfg(windows)]
        let name = {
            use std::os::windows::ffi::OsStringExt as _;
            std::ffi::OsString::from_wide(&[u16::from(b's'), 0xd800])
        };
        fs::write(root.join(name), "").unwrap();
        assert!(failure().contains("invalid doctest capture name"));
    }
}

#[test]
fn selected_tools_use_exact_environment_keys_and_conventional_defaults() {
    assert_eq!(
        selected_rustc(|key| {
            assert_eq!(key, "RUSTC");
            Some("custom-compiler".into())
        }),
        "custom-compiler"
    );
    assert_eq!(selected_rustc(|_| None), "rustc");
    assert_eq!(
        selected_cargo(|key| {
            assert_eq!(key, "CARGO");
            Some("custom-cargo".into())
        }),
        "custom-cargo"
    );
    assert_eq!(selected_cargo(|_| None), "cargo");
    assert_eq!(
        selected_rustdoc_with(
            |key| {
                assert_eq!(key, "RUSTDOC");
                Some("custom-doc".into())
            },
            |_| panic!("override needs no compiler")
        )
        .expect("explicit rustdoc is selected"),
        "custom-doc",
    );
    let error = selected_rustdoc_with(
        |key| match key {
            "RUSTDOC" => None,
            "RUSTC" => Some("custom-compiler".into()),
            _ => panic!("unexpected environment key: {key}"),
        },
        |command| {
            assert_eq!(command.get_program(), "custom-compiler");
            assert_eq!(command.get_args().collect::<Vec<_>>(), ["--print", "sysroot"]);
            Err(std::io::Error::other("compiler unavailable"))
        },
    )
    .expect_err("sysroot discovery failure is returned");
    assert!(error.to_string().contains("failed to ask rustc for its sysroot"), "{error}");
}

#[test]
fn doctest_tools_come_from_the_recipe_and_environment() {
    let recipe = crate::plan::Recipe {
        manifest: Path::new("Cargo.toml"),
        selectors: &[],
        executable: Path::new("checker"),
    };
    let steps = super::CargoDoctests::new(
        &recipe,
        |key| match key {
            "RUSTDOC" => Some("custom-doc".into()),
            "CARGO" => Some("custom-cargo".into()),
            _ => None,
        },
        |_| panic!("an explicit rustdoc needs no sysroot"),
    )
    .expect("explicit tools are selected");
    assert_eq!(
        (steps.manifest, steps.shim, steps.cargo.as_os_str(), steps.rustdoc.as_os_str()),
        (
            Path::new("Cargo.toml"),
            Path::new("checker"),
            OsStr::new("custom-cargo"),
            OsStr::new("custom-doc")
        )
    );
    let Err(error) = super::CargoDoctests::new(&recipe, |_| None, |_| Err(std::io::Error::other("compiler unavailable"))) else {
        panic!("sysroot discovery failure is returned");
    };
    assert!(error.to_string().contains("failed to ask rustc for its sysroot"), "{error}");
}

#[test]
fn rustdoc_capture_records_report_unreadable_entries() {
    let entries = [Err(std::io::Error::other("entry vanished"))];
    let Err(error) = super::rustdoc_records(0, entries.into_iter()) else {
        panic!("an unreadable entry is an error");
    };
    assert!(error.to_string().contains("cannot read doctest capture entry"), "{error}");
}

#[test]
fn rustdoc_wrapper_reports_an_unresolvable_test_builder() {
    let error = super::attest_rustdoc_with(
        &[],
        |_| None,
        || Err(std::io::Error::other("no executable")),
        |_| panic!("rustdoc must not run without a test builder"),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("cannot resolve rustdoc test builder"), "{error}");
}

#[cfg(any(unix, windows))]
#[test]
fn compiler_shim_reports_unrunnable_compilers_and_unknown_directories() {
    let shim = |run: std::io::Result<Output>, cwd: std::io::Result<PathBuf>| {
        let capture = tempfile::tempdir().unwrap();
        let error = super::attest_shim_with(
            &[],
            capture.path(),
            Command::new("rustc"),
            |_| run,
            || cwd,
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .unwrap_err()
        .to_string();
        let [start] = capture_entries(capture.path()).try_into().unwrap();
        assert!(start.starts_with("start-"), "the start record outlives the failure: {start}");
        error
    };
    let error = shim(Err(std::io::Error::other("missing compiler")), Ok("work".into()));
    assert!(error.contains("cannot run doctest compiler"), "{error}");
    let error = shim(Ok(output(0, "", "")), Err(std::io::Error::other("directory removed")));
    assert!(error.contains("cannot resolve doctest compiler directory"), "{error}");
}

#[cfg(any(unix, windows))]
#[test]
fn compiler_shim_runs_the_selected_compiler_and_completes_its_start_record() {
    let capture = tempfile::tempdir().unwrap();
    let mut launched = None;
    let status = super::attest_shim_with(
        &["--edition=2021".into()],
        capture.path(),
        Command::new("custom-rustc"),
        |command| {
            launched = Some((
                command.get_program().to_owned(),
                command.get_args().map(OsStr::to_owned).collect::<Vec<_>>(),
            ));
            Ok(output(0, "", ""))
        },
        || Ok("work".into()),
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(status, ExitCode::SUCCESS);
    let (program, args) = launched.expect("the compiler ran");
    assert_eq!(program, "custom-rustc");
    assert!(args.iter().any(|arg| arg == crate::attest::LINT), "{args:?}");
    let [done, start] = capture_entries(capture.path()).try_into().unwrap();
    let record = read_record(&capture.path().join(&done));
    assert_eq!(
        (record.id.as_str(), record.cwd.as_path(), record.success),
        (start.as_str(), Path::new("work"), true)
    );
}

#[cfg(any(unix, windows))]
#[test]
fn compiler_shim_rejects_an_unrecordable_completion() {
    let capture = tempfile::tempdir().unwrap();
    let mut record = compilation("start-unrecordable", true);
    record.cwd = PathBuf::from(non_unicode("work"));
    let error = complete_shim(record, &output(0, "", ""), &mut Vec::new(), &mut Vec::new(), capture.path()).unwrap_err();
    assert!(error.to_string().contains("cannot write doctest compiler record"), "{error}");
}

#[test]
fn doctest_collection_forwards_every_argument() {
    let target = Path::new("evidence").join("doctests").join("_f_ixture");
    let capture = target.join("captures");
    let command = doctest_command(
        Path::new("Cargo.toml"),
        "[f]ixture",
        &target,
        Path::new("shim"),
        "custom-cargo".into(),
        "selected-rustdoc".into(),
        &capture,
    )
    .unwrap();
    assert_eq!(command.get_program(), "custom-cargo");
    let expected: Vec<_> = [
        "test",
        "--doc",
        "--manifest-path",
        "Cargo.toml",
        "--package",
        "[f]ixture",
        "--all-features",
        "--target-dir",
    ]
    .into_iter()
    .map(OsStr::new)
    .chain([target.as_os_str()])
    .collect();
    let args: Vec<_> = command.get_args().collect();
    assert_eq!(&args[..expected.len()], expected);
    assert_doctest_build_directory(&args[expected.len()..], &target);
    let environment = command.get_envs().collect::<BTreeMap<_, _>>();
    assert_eq!(environment.get(OsStr::new("RUSTDOC")), Some(&Some(OsStr::new("shim"))));
    assert_eq!(
        environment.get(OsStr::new(INNER_RUSTDOC_VAR)),
        Some(&Some(OsStr::new("selected-rustdoc")))
    );
    assert!(environment.get(OsStr::new(RUSTDOC_WRAPPER_VAR)).is_some_and(Option::is_some));
    assert_eq!(environment.get(OsStr::new(CAPTURE_VAR)), Some(&Some(capture.as_os_str())));
}

fn assert_doctest_build_directory(args: &[&OsStr], target: &Path) {
    let [flag, config] = args else {
        panic!("expected one Cargo build directory override: {args:?}");
    };
    assert_eq!(*flag, "--config");
    let config = config.to_str().unwrap().parse::<toml_edit::DocumentMut>().unwrap();
    assert_eq!(config["build"]["build-dir"].as_str(), target.join("build").to_str());
}

#[cfg(windows)]
#[test]
fn doctest_collection_simplifies_windows_cargo_paths_without_changing_capture_path() {
    let ordinary_target = Path::new(r"C:\ws\evidence\doctests");
    let verbatim_target = Path::new(r"\\?\C:\ws\evidence\doctests");
    let capture = verbatim_target.join("doctests-fixture");

    let command = doctest_command(
        Path::new(r"\\?\C:\ws\Cargo.toml"),
        "[f]ixture",
        verbatim_target,
        Path::new("shim"),
        "cargo".into(),
        "rustdoc".into(),
        &capture,
    )
    .unwrap();
    let args: Vec<_> = command.get_args().collect();
    assert!(
        args.windows(2)
            .any(|pair| pair == [OsStr::new("--manifest-path"), OsStr::new(r"C:\ws\Cargo.toml")])
    );
    assert!(
        args.windows(2)
            .any(|pair| pair == [OsStr::new("--target-dir"), ordinary_target.as_os_str()])
    );
    assert_doctest_build_directory(&args[args.len() - 2..], ordinary_target);
    assert_eq!(
        command.get_envs().find(|(key, _)| *key == OsStr::new(CAPTURE_VAR)),
        Some((OsStr::new(CAPTURE_VAR), Some(capture.as_os_str())))
    );
}

#[test]
fn diagnostic_flag_forms_are_removed_without_touching_similar_inputs() {
    let args: Vec<OsString> = [
        "--color=always",
        "--color",
        "never",
        "--error-format",
        "json",
        "--json",
        "artifacts",
        "--error-format=human",
        "--json=diagnostic-short",
        "contains--color=always",
        "--colors=always",
        "input.rs",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    assert_eq!(
        stable_diagnostic_args(&args),
        ["contains--color=always", "--colors=always", "input.rs"].map(OsString::from)
    );
}

#[test]
fn diagnostic_flags_are_normalized_without_dropping_compiler_inputs() {
    let args = [
        "input.rs".into(),
        "--error-format=json".into(),
        "--color".into(),
        "always".into(),
        "--json=diagnostic-rendered-ansi".into(),
        "--cfg".into(),
        "feature=\"x\"".into(),
    ];

    assert_eq!(
        stable_diagnostic_args(&args),
        [OsString::from("input.rs"), OsString::from("--cfg"), OsString::from("feature=\"x\"")]
    );
}

#[test]
fn tool_selection_honors_an_override_and_has_a_default() {
    assert_eq!(tool_or_default(Some("custom".into()), "rustc"), "custom");
    assert_eq!(tool_or_default(None, "rustc"), "rustc");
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
        let error = super::suite_counts(events.join("\n").as_bytes()).err().unwrap();
        assert!(error.to_string().contains("unexpected rustdoc test event"), "{events:?}: {error}");
    }
    let error = super::suite_counts(b"\xff").err().unwrap();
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
        let error = super::suite_counts(results.as_bytes()).err().unwrap();
        assert!(
            error.to_string().contains("inconsistent rustdoc test coverage"),
            "{results}: {error}"
        );
    }
    let (listed, suite) = super::suite_counts(suite(2, 2, &counts(1, 0, 1, 0, 0)).as_bytes()).unwrap();
    assert_eq!((listed, suite.passed, suite.ignored), (2, 1, 1));
}

#[test]
fn rustdoc_capture_reader_joins_starts_with_completions_and_the_passed_count() {
    use std::fs;

    let scope = tempfile::tempdir().unwrap();
    let root = scope.path();
    let suite = |passed: usize| {
        format!(
            "{{\"type\":\"suite\",\"event\":\"started\",\"test_count\":{passed}}}\n{}\
             {{\"type\":\"suite\",\"event\":\"ok\",\"passed\":{passed},\"failed\":0,\"ignored\":0,\"measured\":0,\"filtered_out\":0}}\n",
            "{\"type\":\"test\",\"event\":\"started\",\"name\":\"t\"}\n{\"type\":\"test\",\"event\":\"ok\",\"name\":\"t\"}\n"
                .repeat(passed),
        )
    };
    fs::write(root.join("rustdoc-start"), "").unwrap();
    fs::write(root.join("rustdoc-completed"), "{\"type\":\"bench\",\"event\":\"ok\"}").unwrap();
    let error = super::rustdoc_results(root).err().unwrap();
    assert!(error.to_string().contains("unexpected rustdoc test event"), "{error}");

    fs::write(root.join("start-case"), "").unwrap();
    fs::write(
        root.join("done-start-case"),
        r#"{"id":"start-case","cwd":"work","args":["--edition=2021"],"unused":["alias"],"success":true}"#,
    )
    .unwrap();
    fs::write(root.join("rustdoc-completed"), suite(0)).unwrap();
    let error = super::rustdoc_results(root).err().unwrap();
    assert!(error.to_string().contains("incomplete doctest compiler capture"), "{error}");
    fs::write(root.join("rustdoc-completed"), suite(1)).unwrap();
    let records: Vec<_> = super::rustdoc_results(root).unwrap().collect();
    let [record] = records.as_slice() else {
        panic!("expected one doctest compilation: {records:?}");
    };
    assert_eq!(
        (record.id.as_str(), record.cwd.as_path(), record.args.as_slice(), record.success),
        ("start-case", Path::new("work"), ["--edition=2021".to_owned()].as_slice(), true)
    );
    assert!(record.unused.contains("alias"));
}

#[cfg(any(unix, windows))]
fn non_unicode(prefix: &str) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt as _;
        OsString::from_vec([prefix.as_bytes(), b"\xff"].concat())
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt as _;
        OsString::from_wide(&prefix.encode_utf16().chain([0xD800]).collect::<Vec<_>>())
    }
}

#[cfg(any(unix, windows))]
#[test]
fn doctest_collection_rejects_a_non_unicode_build_directory() {
    let target = std::path::PathBuf::from(non_unicode("target"));
    let error = doctest_command(
        Path::new("Cargo.toml"),
        "fixture",
        &target,
        Path::new("shim"),
        "cargo".into(),
        "rustdoc".into(),
        Path::new("captures"),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("Cargo build directory path is not valid UTF-8"),
        "{error}"
    );
}

fn capture_entries(capture: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(capture)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn compiler_shim_rejects_unusable_captures_and_response_files() {
    let scope = tempfile::tempdir().unwrap();
    let error = super::shim(&[], &scope.path().join("missing")).unwrap_err();
    assert!(error.to_string().contains("cannot start doctest compiler attestation"), "{error}");

    let nested = scope.path().join("nested.args");
    std::fs::write(&nested, "--version\n@inner.args\n").unwrap();
    let missing = scope.path().join("missing.args");
    for (arg, expected) in [
        (format!("@{}", missing.display()), "cannot read rustdoc compiler response file"),
        (format!("@{}", nested.display()), "nested rustdoc compiler response file"),
    ] {
        let capture = tempfile::tempdir().unwrap();
        let error = super::shim(&[arg.into()], capture.path()).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
        let [start] = capture_entries(capture.path()).try_into().unwrap();
        assert!(start.starts_with("start-"), "{start}");
    }
    #[cfg(any(unix, windows))]
    {
        let capture = tempfile::tempdir().unwrap();
        let error = super::shim(&[non_unicode("--cfg=")], capture.path()).unwrap_err();
        assert!(error.to_string().contains("non-Unicode doctest compiler option"), "{error}");
    }
}

#[test]
fn compiler_shim_expands_response_files_and_completes_its_start_record() {
    let scope = tempfile::tempdir().unwrap();
    let response = scope.path().join("compiler.args");
    std::fs::write(&response, "--version\n--color=always\n").unwrap();
    let capture = scope.path().join("captures");
    std::fs::create_dir(&capture).unwrap();
    let status = super::shim(&[format!("@{}", response.display()).into()], &capture).unwrap();
    assert_eq!(status, std::process::ExitCode::SUCCESS);
    let [done, start] = capture_entries(&capture).try_into().unwrap();
    assert_eq!(done, format!("done-{start}"));
    let record: super::Compilation = serde_json::from_slice(&std::fs::read(capture.join(&done)).unwrap()).unwrap();
    assert_eq!(record.id, start);
    assert_eq!(record.args, ["--version"]);
    assert!(record.success && record.unused.is_empty());
}

#[cfg(unix)]
fn exit_status(code: u8) -> std::process::ExitStatus {
    use std::os::unix::process::ExitStatusExt as _;
    std::process::ExitStatus::from_raw(i32::from(code) << 8)
}

#[cfg(windows)]
fn exit_status(code: u8) -> std::process::ExitStatus {
    use std::os::windows::process::ExitStatusExt as _;
    std::process::ExitStatus::from_raw(u32::from(code))
}

#[cfg(any(unix, windows))]
fn output(code: u8, stdout: &str, stderr: &str) -> Output {
    Output {
        status: exit_status(code),
        stdout: stdout.into(),
        stderr: stderr.into(),
    }
}

/// A sink that accepts `accepted` writes and then fails.
struct Closing {
    accepted: usize,
}

impl Write for Closing {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.accepted == 0 {
            return Err(std::io::Error::other("sink closed"));
        }
        self.accepted -= 1;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn compilation(id: &str, success: bool) -> Compilation {
    Compilation {
        id: id.into(),
        cwd: "work".into(),
        args: vec!["--edition=2021".into()],
        unused: BTreeSet::new(),
        success,
    }
}

fn read_record(path: &Path) -> Compilation {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[cfg(any(unix, windows))]
#[test]
fn compiler_shim_forwards_only_rendered_diagnostics_and_records_the_compile_result() {
    let capture = tempfile::tempdir().unwrap();
    let stderr = [
        r#"{"$message_type":"diagnostic","code":null,"level":"warning","rendered":"warning: shown\n"}"#,
        r#"{"$message_type":"future_incompat","rendered":"hidden\n"}"#,
        r#"{"$message_type":"diagnostic","code":null,"level":"note"}"#,
        "plain noise",
        r#"{"$message_type":"unused_extern","lint_level":"force-warn","unused_extern_names":["alias"]}"#,
    ]
    .join("\n");
    let (mut stdout, mut diagnostics) = (Vec::new(), Vec::new());
    let status = complete_shim(
        compilation("start-ok", true),
        &output(0, "compiled\n", &stderr),
        &mut stdout,
        &mut diagnostics,
        capture.path(),
    )
    .unwrap();
    assert_eq!(status, ExitCode::SUCCESS);
    assert_eq!(
        (stdout.as_slice(), diagnostics.as_slice()),
        (b"compiled\n".as_slice(), b"warning: shown\n".as_slice())
    );
    let record = read_record(&capture.path().join("done-start-ok"));
    assert_eq!((record.id.as_str(), record.success), ("start-ok", true));
    assert_eq!(record.unused, BTreeSet::from(["alias".to_owned()]));

    let status = complete_shim(
        compilation("start-failed", false),
        &output(1, "", ""),
        &mut Vec::new(),
        &mut Vec::new(),
        capture.path(),
    )
    .unwrap();
    assert_eq!(status, ExitCode::FAILURE);
    assert!(!read_record(&capture.path().join("done-start-failed")).success);
}

#[cfg(any(unix, windows))]
#[test]
fn compiler_shim_rejects_abnormal_compiles_and_unforwardable_output() {
    let capture = tempfile::tempdir().unwrap();
    let diagnostic = r#"{"$message_type":"diagnostic","code":null,"level":"warning","rendered":"warning\n"}"#;
    let complete = |id: &str, output: &Output, mut stdout: &mut dyn Write, mut stderr: &mut dyn Write| {
        complete_shim(compilation(id, false), output, &mut stdout, &mut stderr, capture.path())
            .unwrap_err()
            .to_string()
    };
    for (id, output, expected) in [
        ("start-crashed", output(101, "", ""), "terminated without a normal compile result"),
        (
            "start-invalid",
            output(0, "", r#"{"$message_type":"artifact"}"#),
            "rustc artifact message did not identify its output",
        ),
    ] {
        let error = complete(id, &output, &mut Vec::new(), &mut Vec::new());
        assert!(error.contains(expected), "{expected}: {error}");
    }
    let error = complete("start-stdout", &output(0, "out", ""), &mut Closing { accepted: 0 }, &mut Vec::new());
    assert!(error.contains("cannot forward doctest compiler stdout"), "{error}");
    let error = complete(
        "start-stderr",
        &output(0, "", diagnostic),
        &mut Vec::new(),
        &mut Closing { accepted: 0 },
    );
    assert!(error.contains("cannot forward doctest compiler diagnostics"), "{error}");
    for id in ["start-crashed", "start-invalid", "start-stdout", "start-stderr"] {
        assert!(!capture.path().join(format!("done-{id}")).exists(), "{id}");
    }
    std::fs::write(capture.path().join("done-start-twice"), "").unwrap();
    let error = complete("start-twice", &output(0, "", ""), &mut Vec::new(), &mut Vec::new());
    assert!(error.contains("cannot complete doctest compiler attestation"), "{error}");
}

/// What `rustdoc_with` asked to run: program, arguments and environment changes.
type Launch = (OsString, Vec<OsString>, Vec<(OsString, Option<OsString>)>);

fn wrap_rustdoc(
    capture: Option<&Path>,
    inner: Option<&str>,
    result: std::io::Result<Output>,
    stderr: &mut impl Write,
) -> (super::Result<ExitCode>, Option<Launch>) {
    let args = [OsString::from("--crate-name=app"), OsString::from("src/lib.rs")];
    let mut launch = None;
    let status = rustdoc_with(
        &args,
        capture.map(Path::to_path_buf),
        Path::new("shim-exe"),
        inner.map(OsString::from),
        |command| {
            launch = Some((
                command.get_program().to_owned(),
                command.get_args().map(OsStr::to_owned).collect(),
                command
                    .get_envs()
                    .map(|(key, value)| (key.to_owned(), value.map(OsStr::to_owned)))
                    .collect(),
            ));
            result
        },
        stderr,
    );
    (status, launch)
}

#[cfg(any(unix, windows))]
#[test]
fn rustdoc_wrapper_compiles_doctests_only_through_the_shim_and_records_their_results() {
    let scope = tempfile::tempdir().unwrap();
    let mut stderr = Vec::new();
    let (status, launch) = wrap_rustdoc(
        Some(scope.path()),
        Some("custom-rustdoc"),
        Ok(output(0, "suite results", "rustdoc warning\n")),
        &mut stderr,
    );
    assert_eq!(status.unwrap(), ExitCode::SUCCESS);
    let (program, args, envs) = launch.unwrap();
    assert_eq!(program, "custom-rustdoc");
    assert_eq!(
        args,
        [
            "--crate-name=app",
            "src/lib.rs",
            "-Z",
            "unstable-options",
            "--no-run",
            "--merge-doctests=no",
            "--test-args=-Z unstable-options --format=json",
            "--test-builder",
            "shim-exe",
        ]
        .map(OsString::from)
    );
    assert_eq!(envs, [(OsString::from(RUSTDOC_WRAPPER_VAR), None)]);
    assert_eq!(stderr, b"rustdoc warning\n");
    assert!(scope.path().join("rustdoc-start").is_file());
    assert_eq!(std::fs::read(scope.path().join("rustdoc-completed")).unwrap(), b"suite results");

    let failed = tempfile::tempdir().unwrap();
    let mut stderr = Vec::new();
    let (status, launch) = wrap_rustdoc(Some(failed.path()), None, Ok(output(1, "details\n", "error\n")), &mut stderr);
    assert_eq!(status.unwrap(), ExitCode::FAILURE);
    assert_eq!(launch.unwrap().0, "rustdoc");
    assert_eq!(stderr, b"error\ndetails\n");
    assert!(failed.path().join("rustdoc-start").is_file());
    assert!(!failed.path().join("rustdoc-completed").exists());
}

#[cfg(any(unix, windows))]
#[test]
fn rustdoc_wrapper_reports_each_unrecordable_or_unforwardable_step() {
    let (status, launch) = wrap_rustdoc(None, None, Ok(output(0, "", "")), &mut Vec::new());
    assert!(status.unwrap_err().to_string().contains("missing rustdoc capture directory"));
    assert!(launch.is_none());

    let started = tempfile::tempdir().unwrap();
    std::fs::write(started.path().join("rustdoc-start"), "").unwrap();
    let (status, launch) = wrap_rustdoc(Some(started.path()), None, Ok(output(0, "", "")), &mut Vec::new());
    assert!(status.unwrap_err().to_string().contains("cannot record rustdoc start"));
    assert!(launch.is_none());

    let scope = tempfile::tempdir().unwrap();
    let completed = scope.path().join("completed");
    std::fs::create_dir_all(completed.join("rustdoc-completed")).unwrap();
    let mut accepted = Closing { accepted: 1 };
    for (step, (result, sink, expected)) in [
        (
            Err(std::io::Error::other("no rustdoc")),
            None,
            "cannot run rustdoc for compile-only evidence",
        ),
        (Ok(output(0, "", "warning")), Some(0), "cannot forward rustdoc diagnostics"),
        (Ok(output(1, "details", "error")), Some(1), "cannot forward rustdoc failure details"),
        (Ok(output(0, "results", "")), None, "cannot record completed rustdoc results"),
    ]
    .into_iter()
    .enumerate()
    {
        let capture = if expected.contains("completed") {
            completed.clone()
        } else {
            let capture = scope.path().join(step.to_string());
            std::fs::create_dir(&capture).unwrap();
            capture
        };
        let status = match sink {
            Some(accepted) => wrap_rustdoc(Some(&capture), None, result, &mut Closing { accepted }).0,
            None => wrap_rustdoc(Some(&capture), None, result, &mut accepted).0,
        };
        assert!(status.unwrap_err().to_string().contains(expected), "{expected}");
    }
}

#[test]
fn doctest_compilation_is_named_when_cargo_cannot_run() {
    let scope = tempfile::tempdir().unwrap();
    let error = super::compile_doctests(Command::new(scope.path().join("missing-cargo")))
        .err()
        .unwrap();
    assert!(error.to_string().contains("could not run `cargo test --doc`"), "{error}");
}

const TUPLE: &str = "x86_64-unknown-linux-gnu";

/// Doctest steps that plan a job per package and write `records` as the compiled doctests' captures.
#[derive(Default)]
struct Steps {
    /// The step that fails, with the number of successful calls it allows first.
    fail: Option<(&'static str, usize)>,
    features: BTreeSet<String>,
    /// Captured compilations: identifier, unused alias and success.
    records: Vec<(&'static str, Option<&'static str>, bool)>,
    calls: Vec<String>,
    launches: Vec<(String, PathBuf, PathBuf)>,
}

impl Steps {
    fn step(&mut self, name: &str) -> super::Result<()> {
        let calls = self.calls.iter().filter(|call| call.starts_with(name)).count();
        self.calls.push(name.to_owned());
        if self.fail.is_some_and(|(failing, after)| failing == name && after == calls) {
            ohno::bail!("injected {name} failure");
        }
        Ok(())
    }
}

impl DoctestSteps for Steps {
    fn command(&mut self, package_spec: &str, target_dir: &Path, capture: &Path) -> super::Result<Command> {
        self.step("command")?;
        self.launches
            .push((package_spec.to_owned(), target_dir.to_owned(), capture.to_owned()));
        Ok(Command::new("cargo"))
    }

    fn plan(&mut self, _: Command, _: &Path, packages: &Packages<'_>, package_id: &str) -> super::Result<(Job, Platforms)> {
        self.step("plan")?;
        let name = packages
            .ids
            .iter()
            .find(|(_, id)| *id == package_id)
            .map(|(name, _)| name.clone())
            .unwrap();
        let job = Job {
            consumer: Variant {
                target: Target {
                    package: package_id.to_owned(),
                    kind: vec!["lib".to_owned()],
                    name,
                    source: "src/lib.rs".to_owned(),
                },
                platform: None,
                profile: "test".to_owned(),
                plan_profile: "test".to_owned(),
                mode: "doctest".to_owned(),
                features: self.features.clone(),
            },
            edges: Vec::new(),
        };
        let platforms = Platforms::from([(
            None,
            PlatformContext {
                tuple: TUPLE.to_owned(),
                cfg: Vec::new(),
            },
        )]);
        Ok((job, platforms))
    }

    fn compile(&mut self, _: Command) -> super::Result<Vec<Artifact>> {
        self.step("compile")?;
        let capture = &self.launches.last().unwrap().2;
        let count = self.records.len();
        let mut suite = vec![json!({"type": "suite", "event": "started", "test_count": count})];
        for (id, unused, success) in &self.records {
            suite.push(json!({"type": "test", "event": "started", "name": id}));
            suite.push(json!({"type": "test", "event": "ok", "name": id}));
            let mut record = compilation(id, *success);
            record.unused.extend(unused.map(str::to_owned));
            std::fs::write(capture.join(id), "").unwrap();
            std::fs::write(capture.join(format!("done-{id}")), serde_json::to_vec(&record).unwrap()).unwrap();
        }
        suite.push(json!({
            "type": "suite", "event": "ok", "passed": count, "failed": 0, "ignored": 0, "measured": 0, "filtered_out": 0
        }));
        let suite: Vec<_> = suite.iter().map(Value::to_string).collect();
        std::fs::write(capture.join("rustdoc-start"), "").unwrap();
        std::fs::write(capture.join("rustdoc-completed"), suite.join("\n")).unwrap();
        Ok(Vec::new())
    }

    fn bind(
        &mut self,
        job: &Job,
        record: Compilation,
        _: &[Artifact],
        _: &Packages<'_>,
        app: &Applicability<'_>,
    ) -> super::Result<Observation> {
        self.step("bind")?;
        assert!(app.platforms.is_some_and(|platforms| platforms[&None].tuple == TUPLE));
        Ok(Observation {
            id: record.id,
            phase: Phase::Doctests,
            job: job.clone(),
            test_harness: false,
            test_compilation: true,
            lint_unused: record.unused,
            slots: Vec::new(),
        })
    }
}

fn package_json(root: &Path, name: &str, dir: &str, doctests: &[bool]) -> Value {
    let base = root.join(dir);
    let targets: Vec<_> = doctests
        .iter()
        .map(|doctest| {
            json!({
                "kind": ["lib"], "crate_types": ["lib"], "name": name, "src_path": base.join("src").join("lib.rs"),
                "edition": "2021", "doc": true, "doctest": doctest, "test": true, "required-features": []
            })
        })
        .collect();
    json!({
        "name": name, "version": "0.1.0", "id": name, "license": null, "license_file": null, "description": null,
        "source": null, "dependencies": [], "features": {}, "targets": targets,
        "manifest_path": base.join("Cargo.toml"), "metadata": {}, "publish": null, "authors": [], "categories": [],
        "keywords": [], "readme": null, "repository": null, "homepage": null, "documentation": null,
        "edition": "2021", "links": null, "default_run": null, "rust_version": null
    })
}

/// Workspace members `zed` and `app` with doctests, `quiet` without, and `skipped` that is never selected.
struct Members {
    _dir: tempfile::TempDir,
    metadata: cargo_metadata::Metadata,
}

impl Members {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let packages = [
            package_json(&root, "zed", "zed", &[true]),
            package_json(&root, "app", "", &[false, true]),
            package_json(&root, "quiet", "quiet", &[false]),
            package_json(&root, "skipped", "skipped", &[true]),
        ];
        let metadata = serde_json::from_value(json!({
            "workspace_members": ["zed", "app", "quiet", "skipped"], "workspace_default_members": [], "packages": packages,
            "resolve": null, "target_directory": root.join("target"), "workspace_root": root, "version": 1, "metadata": {}
        }))
        .expect("the synthetic metadata follows Cargo's JSON format");
        Self { _dir: dir, metadata }
    }

    fn workspace(&self, names: &[&str]) -> crate::Workspace {
        crate::Workspace {
            packages: names
                .iter()
                .map(|name| crate::verdict::Package {
                    name: (*name).to_owned(),
                    version: "0.1.0".to_owned(),
                    manifest_path: self
                        .metadata
                        .packages
                        .iter()
                        .find(|package| package.name.as_str() == *name)
                        .unwrap()
                        .manifest_path
                        .clone()
                        .into_std_path_buf(),
                    declared: Vec::new(),
                    allowed: BTreeSet::new(),
                })
                .collect(),
            allowed: BTreeSet::new(),
            evidence_target_dir: tempfile::tempdir().unwrap(),
        }
    }

    fn id(&self, name: &str) -> String {
        Packages::new(&self.metadata).ids[name].clone()
    }

    fn collect(
        &self,
        workspace: &crate::Workspace,
        selected: &[&str],
        declarations: &[Declaration],
        pending: &[usize],
        steps: &mut Steps,
    ) -> super::Result<(Vec<super::Coverage>, BTreeSet<usize>)> {
        let app = Applicability {
            declarations,
            resolve: &[],
            platforms: None,
        };
        collect_with(
            workspace,
            &Packages::new(&self.metadata),
            &selected.iter().map(|name| self.id(name)).collect(),
            &app,
            &pending.iter().copied().collect(),
            steps,
        )
    }
}

fn declaration(owner: &str, kind: Kind, target: Option<&str>, activators: Option<&[&str]>) -> Declaration {
    Declaration {
        owner: owner.to_owned(),
        manifest: "Cargo.toml".to_owned(),
        name: "dep".to_owned(),
        kind,
        target: target.map(str::to_owned),
        package: "dep".to_owned(),
        optional: activators.is_some(),
        activators: activators.unwrap_or_default().iter().map(|name| (*name).to_owned()).collect(),
        default_features: true,
        features: BTreeSet::new(),
        requirement: "^1".to_owned(),
        exclusion: None,
        missing_lib: false,
    }
}

#[test]
fn doctest_collection_reports_an_undiscoverable_rustdoc_before_compiling() {
    let members = Members::new();
    let workspace = members.workspace(&["app"]);
    let recipe = crate::plan::Recipe {
        manifest: Path::new("Cargo.toml"),
        selectors: &[],
        executable: Path::new("checker"),
    };
    let app = Applicability {
        declarations: &[],
        resolve: &[],
        platforms: None,
    };
    let Err(error) = super::collect(
        &recipe,
        &workspace,
        &Packages::new(&members.metadata),
        &BTreeSet::from([members.id("app")]),
        &app,
        &BTreeSet::from([0]),
        |key| (key == "RUSTC").then(|| "cargo-unused-deps-missing-rustc".into()),
    ) else {
        panic!("a rustc that cannot report its sysroot stops doctest collection");
    };
    assert!(error.to_string().contains("failed to ask rustc for its sysroot"), "{error}");
}

#[test]
fn doctest_collection_compiles_only_packages_whose_doctests_can_show_a_pending_declaration() {
    let members = Members::new();
    let app = members.id("app");
    let declarations = [
        declaration(&app, Kind::Normal, None, None),
        declaration(&app, Kind::Dev, Some(TUPLE), None),
        declaration(&app, Kind::Build, None, None),
        declaration(&members.id("quiet"), Kind::Normal, None, None),
        declaration(&app, Kind::Normal, Some("cfg(windows)"), None),
        declaration(&app, Kind::Normal, None, Some(&["missing"])),
        declaration(&app, Kind::Dev, None, Some(&["extra"])),
    ];
    let workspace = members.workspace(&["app", "quiet", "skipped"]);
    for (pending, compiled) in [
        (vec![], false),
        (vec![2, 3, 4, 5], false),
        (vec![0], true),
        (vec![1], true),
        (vec![6], true),
    ] {
        let mut steps = Steps {
            features: BTreeSet::from(["extra".to_owned()]),
            ..Steps::default()
        };
        let (coverage, active) = members
            .collect(&workspace, &["app", "quiet"], &declarations, &pending, &mut steps)
            .unwrap();
        assert_eq!(active, BTreeSet::from([0, 1]), "{pending:?}");
        assert_eq!(coverage.len(), usize::from(compiled), "{pending:?}");
        let expected: &[&str] = if compiled {
            &["command", "plan", "command", "compile"]
        } else {
            &["command", "plan"]
        };
        assert_eq!(steps.calls, expected, "{pending:?}");
        let [(spec, target, capture)] = steps.launches.first_chunk::<1>().unwrap().clone();
        assert_eq!(spec, "[a]pp");
        assert_eq!(target, workspace.evidence_target_dir.path().join("doctests").join("_a_pp"));
        assert_eq!(capture, target.join("captures"));
        assert!(capture.is_dir());
        assert!(steps.launches.iter().all(|launch| launch.0 == "[a]pp"));
    }
}

#[test]
fn doctest_collection_binds_successful_compilations_in_canonical_order() {
    let members = Members::new();
    let declarations = [
        declaration(&members.id("app"), Kind::Normal, None, None),
        declaration(&members.id("zed"), Kind::Normal, None, None),
    ];
    let workspace = members.workspace(&["zed", "app"]);
    let mut steps = Steps {
        records: vec![("start-b", None, true), ("start-a", Some("alias"), true), ("start-c", None, false)],
        ..Steps::default()
    };
    let (coverage, _) = members
        .collect(&workspace, &["zed", "app"], &declarations, &[0, 1], &mut steps)
        .unwrap();
    assert_eq!(
        coverage
            .iter()
            .map(|coverage| coverage.job.consumer.target.name.as_str())
            .collect::<Vec<_>>(),
        ["app", "zed"]
    );
    for coverage in &coverage {
        let observed: Vec<_> = coverage
            .observed
            .iter()
            .map(|observation| (observation.id.as_str(), observation.lint_unused.len()))
            .collect();
        assert_eq!(observed, [("0", 0), ("1", 1)]);
    }
    assert_eq!(steps.calls.iter().filter(|call| *call == "bind").count(), 4);
}

#[test]
fn doctest_collection_reports_each_failing_step_with_its_package() {
    let members = Members::new();
    let declarations = [declaration(&members.id("app"), Kind::Normal, None, None)];
    let workspace = members.workspace(&["app"]);
    for (fail, expected) in [
        (Some(("command", 0)), "injected command failure"),
        (Some(("plan", 0)), "injected plan failure"),
        (Some(("command", 1)), "injected command failure"),
        (Some(("compile", 0)), "failed while collecting doctest evidence for app"),
        (Some(("bind", 0)), "injected bind failure"),
    ] {
        let mut steps = Steps {
            fail,
            records: vec![("start-a", None, true)],
            ..Steps::default()
        };
        let error = members.collect(&workspace, &["app"], &declarations, &[0], &mut steps).unwrap_err();
        assert!(error.to_string().contains(expected), "{expected}: {error}");
    }

    let mut steps = Steps::default();
    let error = members.collect(&workspace, &["app"], &declarations, &[0], &mut steps).unwrap_err();
    assert!(error.to_string().contains("doctest results for app"), "{error}");
    let error = members
        .collect(&members.workspace(&["zed"]), &["app"], &declarations, &[0], &mut Steps::default())
        .unwrap_err();
    assert!(error.to_string().contains("missing doctest package selector"), "{error}");
    let invalid = [declaration(&members.id("app"), Kind::Normal, Some("cfg("), None)];
    let error = members
        .collect(&workspace, &["app"], &invalid, &[0], &mut Steps::default())
        .unwrap_err();
    assert!(error.to_string().contains("unsupported Cargo platform"), "{error}");

    let blocked = members.workspace(&["app"]);
    std::fs::write(blocked.evidence_target_dir.path().join("doctests"), "").unwrap();
    let mut steps = Steps::default();
    let error = members.collect(&blocked, &["app"], &declarations, &[0], &mut steps).unwrap_err();
    assert!(error.to_string().contains("cannot create doctest capture directory"), "{error}");
    assert_eq!(steps.calls, Vec::<String>::new());
}
