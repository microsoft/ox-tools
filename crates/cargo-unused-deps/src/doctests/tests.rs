// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;

use super::{
    CAPTURE_VAR, INNER_RUSTDOC_VAR, RUSTDOC_WRAPPER_VAR, doctest_command, rustdoc_in_sysroot, selected_cargo, selected_rustc,
    selected_rustdoc_with, stable_diagnostic_args, tool_or_default,
};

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
