// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use super::{
    INNER_ARGUMENTS_VAR, INNER_COMPILER_VAR, INNER_RECEIPT_VAR, INNER_WRAPPER_VAR, cargo_home_in, evidence_rustc_arg, evidence_rustc_args,
    failure_diagnostics, has_workspace_wrapper_config, wrapper, wrapper_with,
};

/// Runs the wrapper with only `variables` set, plus the capture directory.
fn wrapper_error(capture: &Path, args: &[&str], variables: &[(&str, OsString)]) -> String {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let environment = |key: &str| {
        if key == crate::attest::CAPTURE_VAR {
            return Some(capture.as_os_str().to_owned());
        }
        variables.iter().find(|(name, _)| *name == key).map(|(_, value)| value.clone())
    };
    wrapper_with(&args, environment, std::env::current_exe, |path, contents| {
        std::fs::write(path, contents)
    })
    .expect_err("the wrapper invocation is incomplete")
    .to_string()
}

#[test]
fn chained_compiler_invocations_require_a_fresh_receipt_and_an_argument_attestation() {
    let capture = tempfile::tempdir().unwrap();
    let receipt = || capture.path().join("receipt").into_os_string();
    let compiler = (INNER_COMPILER_VAR, OsString::from("rustc"));
    let error = |variables: &[(&str, OsString)]| {
        let _ = std::fs::remove_file(receipt());
        wrapper_error(capture.path(), &["--crate-name", "app"], variables)
    };

    let attestation = |name: &str, contents: &str| {
        let path = capture.path().join(name);
        std::fs::write(&path, contents).unwrap();
        (INNER_ARGUMENTS_VAR, path.into_os_string())
    };

    assert!(error(std::slice::from_ref(&compiler)).contains("missing workspace wrapper receipt path"));
    let missing = error(&[compiler.clone(), (INNER_RECEIPT_VAR, receipt())]);
    assert!(missing.contains("missing wrapper argv attestation"), "{missing}");
    let absent = (INNER_ARGUMENTS_VAR, capture.path().join("absent").into_os_string());
    let unreadable = error(&[compiler.clone(), (INNER_RECEIPT_VAR, receipt()), absent]);
    assert!(unreadable.contains("cannot read wrapper argv attestation"), "{unreadable}");
    let invalid = error(&[compiler.clone(), (INNER_RECEIPT_VAR, receipt()), attestation("invalid", "[")]);
    assert!(invalid.contains("invalid wrapper argv attestation"), "{invalid}");
    let changed = error(&[compiler.clone(), (INNER_RECEIPT_VAR, receipt()), attestation("changed", "[]")]);
    assert!(changed.contains("workspace wrapper changed compiler arguments"), "{changed}");

    std::fs::write(receipt(), "").unwrap();
    let args = wrapper_error(capture.path(), &[], &[compiler, (INNER_RECEIPT_VAR, receipt())]);
    assert!(args.contains("cannot record workspace wrapper forwarding"), "{args}");
}

#[test]
fn outer_compiler_invocations_need_a_compiler_and_a_runnable_inner_wrapper() {
    let capture = tempfile::tempdir().unwrap();
    let error = wrapper_error(capture.path(), &[], &[]);
    assert!(error.contains("rustc wrapper was invoked without a compiler path"), "{error}");

    let inner = (INNER_WRAPPER_VAR, capture.path().join("missing-wrapper").into_os_string());
    let error = wrapper_error(capture.path(), &["rustc", "-vV"], std::slice::from_ref(&inner));
    assert!(error.contains("cannot run chained workspace wrapper"), "{error}");
    let error = wrapper_error(&capture.path().join("missing"), &["rustc", "-vV"], std::slice::from_ref(&inner));
    assert!(error.contains("cannot create workspace wrapper receipt directory"), "{error}");

    let environment = |key: &str| match key {
        crate::attest::CAPTURE_VAR => Some(capture.path().as_os_str().to_owned()),
        INNER_WRAPPER_VAR => Some(inner.1.clone()),
        _ => None,
    };
    let unresolved = || Err(std::io::Error::other("no executable path"));
    let error = wrapper_with(&[OsString::from("rustc")], environment, unresolved, |_, _| {
        unreachable!("resolution fails first")
    })
    .expect_err("the attestation must name this executable")
    .to_string();
    assert!(error.contains("cannot resolve compiler attestation executable"), "{error}");
}

#[test]
fn an_unwritable_argument_attestation_stops_before_the_inner_wrapper_runs() {
    let capture = tempfile::tempdir().unwrap();
    // Spawning this missing wrapper would fail with a different error, so the result proves nothing ran.
    let inner = capture.path().join("missing-wrapper").into_os_string();
    let environment = |key: &str| match key {
        crate::attest::CAPTURE_VAR => Some(capture.path().as_os_str().to_owned()),
        INNER_WRAPPER_VAR => Some(inner.clone()),
        _ => None,
    };
    let mut attested = None;
    let error = wrapper_with(
        &[OsString::from("rustc"), OsString::from("--crate-name"), OsString::from("app")],
        environment,
        std::env::current_exe,
        |path, contents| {
            attested = Some((path.to_path_buf(), contents));
            Err(std::io::Error::other("disk full"))
        },
    )
    .expect_err("an unwritable attestation must stop the wrapper")
    .to_string();

    assert!(error.contains("cannot write workspace wrapper argv attestation"), "{error}");
    assert!(!error.contains("cannot run chained workspace wrapper"), "{error}");
    let (path, contents) = attested.expect("the attestation was offered to the writer");
    assert!(path.starts_with(capture.path()), "{}", path.display());
    let arguments: Vec<OsString> = serde_json::from_str(&contents).expect("the attestation is the serialized argv");
    assert_eq!(arguments.first().map(OsString::as_os_str), Some(OsStr::new("--crate-name")));
    assert!(arguments.iter().any(|argument| argument == "--force-warn"), "{arguments:?}");
}

#[test]
fn either_workspace_wrapper_environment_key_is_detected_independently() {
    for key in ["RUSTC_WORKSPACE_WRAPPER", "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"] {
        assert!(
            has_workspace_wrapper_config(&format!("[env]\n{key} = \"wrapper\"\n")).expect("valid config"),
            "{key}"
        );
    }
    for key in ["OTHER", "RUSTC_WRAPPER"] {
        assert!(
            !has_workspace_wrapper_config(&format!("[env]\n{key} = \"wrapper\"\n")).expect("valid config"),
            "{key}"
        );
    }
}

#[test]
fn compiler_wrapper_requires_a_capture_directory() {
    let missing = wrapper(&[OsString::from("rustc")]).expect_err("a wrapper without a capture directory is an error");
    assert!(
        missing
            .to_string()
            .contains("compile-evidence wrapper was invoked without a capture directory"),
        "{missing}"
    );
}

#[test]
fn compiler_wrapper_keeps_unused_extern_diagnostics_visible() {
    for (input, expected) in [
        (
            "--json=diagnostic-rendered-ansi,artifacts,future-incompat,unused-externs-silent",
            Some("--json=diagnostic-rendered-ansi,artifacts,future-incompat"),
        ),
        ("--json=artifacts,unused-externs", Some("--json=artifacts")),
        ("--json=unused-externs-silent", None),
        ("--json=", None),
        ("--cfg=unused-externs-silent", Some("--cfg=unused-externs-silent")),
    ] {
        assert_eq!(evidence_rustc_arg(&OsString::from(input)).as_deref(), expected.map(OsStr::new));
    }
    for input in ["--extern=dep=/path/libdep.rlib", "--json=artifacts"] {
        let arg = OsString::from(input);
        assert!(matches!(evidence_rustc_arg(&arg), Some(Cow::Borrowed(value)) if value == arg.as_os_str()));
    }
}

#[test]
fn compiler_wrapper_filters_the_complete_json_argument_stream() {
    for (input, expected) in [
        (
            vec![
                "--cfg",
                "custom",
                "--json",
                "diagnostic-rendered-ansi,unused-externs,artifacts,unused-externs-silent",
                "--extern=dep=/path/libdep.rlib",
                "--json=unused-externs",
            ],
            vec![
                "--cfg",
                "custom",
                "--json=diagnostic-rendered-ansi,artifacts",
                "--extern=dep=/path/libdep.rlib",
            ],
        ),
        (
            vec!["--json", "unused-externs-silent", "--crate-name", "fixture"],
            vec!["--crate-name", "fixture"],
        ),
        (vec!["--json", "artifacts"], vec!["--json", "artifacts"]),
        (vec!["--json", ""], vec![]),
        (vec!["--json"], vec!["--json"]),
        (vec!["--json", "unknown-option"], vec!["--json", "unknown-option"]),
    ] {
        let args: Vec<OsString> = input.into_iter().map(OsString::from).collect();
        let expected: Vec<OsString> = expected.into_iter().map(OsString::from).collect();
        assert_eq!(
            evidence_rustc_args(&args).into_iter().map(Cow::into_owned).collect::<Vec<_>>(),
            expected,
            "compiler arguments: {args:?}"
        );
    }
}

#[test]
fn compiler_wrapper_json_modes_preserve_unused_dependency_evidence() {
    for notification in ["unused-externs", "unused-externs-silent"] {
        for json_args in [
            vec![format!("--json={notification}")],
            vec!["--json".to_owned(), notification.to_owned()],
        ] {
            let mut compiler_args = vec![OsString::from("--cfg"), "custom_evidence".into()];
            compiler_args.extend(json_args.into_iter().map(OsString::from));
            compiler_args.extend(["--extern=dead=libdead.rlib".into(), "--extern=used=libused.rlib".into()]);
            assert_eq!(
                evidence_rustc_args(&compiler_args)
                    .into_iter()
                    .map(Cow::into_owned)
                    .collect::<Vec<_>>(),
                [
                    "--cfg",
                    "custom_evidence",
                    "--extern=dead=libdead.rlib",
                    "--extern=used=libused.rlib"
                ],
                "compiler arguments: {compiler_args:?}"
            );
        }
    }
}

#[cfg(any(unix, windows))]
#[test]
fn compiler_wrapper_preserves_non_utf8_json_values() {
    #[cfg(unix)]
    let value = {
        use std::os::unix::ffi::OsStringExt as _;
        OsString::from_vec(vec![0xff])
    };
    #[cfg(windows)]
    let value = {
        use std::os::windows::ffi::OsStringExt as _;
        OsString::from_wide(&[0xd800])
    };
    let args = vec!["--json".into(), value, "--crate-name".into(), "fixture".into()];
    assert_eq!(
        evidence_rustc_args(&args).into_iter().map(Cow::into_owned).collect::<Vec<_>>(),
        args
    );
}

#[test]
fn configured_workspace_wrappers_are_detected() {
    assert!(has_workspace_wrapper_config("build.rustc-workspace-wrapper = \"workspace-wrapper\"\n").expect("configuration is valid"));
    assert!(
        has_workspace_wrapper_config("[env]\nCARGO_BUILD_RUSTC_WORKSPACE_WRAPPER = \"workspace-wrapper\"\n")
            .expect("configuration is valid")
    );
    assert!(!has_workspace_wrapper_config("build.rustc-wrapper = \"outer-wrapper\"\n").expect("configuration is valid"));
    has_workspace_wrapper_config("[build").expect_err("malformed Cargo configuration must fail");
}

#[test]
fn cargo_home_follows_cargo_environment_precedence() {
    let current = Path::new("workspace");
    let absolute = PathBuf::from(if cfg!(windows) { r"C:\fixture" } else { "/fixture" });
    assert_eq!(
        cargo_home_in(current, Some("relative-home".into()), None, None),
        Some(current.join("relative-home"))
    );
    assert_eq!(
        cargo_home_in(current, Some(absolute.clone().into()), Some("ignored".into()), None),
        Some(absolute)
    );
    assert_eq!(
        cargo_home_in(current, None, Some("home".into()), Some("profile".into())),
        Some(PathBuf::from("home").join(".cargo"))
    );
    assert_eq!(
        cargo_home_in(current, None, None, Some("profile".into())),
        Some(PathBuf::from("profile").join(".cargo"))
    );
    assert_eq!(
        cargo_home_in(current, Some(OsString::new()), Some("home".into()), None),
        Some(PathBuf::from("home").join(".cargo"))
    );
    assert_eq!(
        cargo_home_in(current, None, Some(OsString::new()), Some("profile".into())),
        Some(PathBuf::from("profile").join(".cargo"))
    );
    assert_eq!(cargo_home_in(current, None, None, None), None);
}

#[test]
fn failed_builds_render_json_diagnostics_and_cargo_errors() {
    let stdout = concat!(
        "{\"reason\":\"compiler-message\",\"message\":{\"level\":\"warning\",\"rendered\":\"warning: unused\\n\"}}\n",
        "{\"reason\":\"compiler-message\",\"message\":{\"level\":\"error\",\"rendered\":\"error: bad source\\n\"}}",
    )
    .as_bytes();

    assert_eq!(
        failure_diagnostics(stdout, b"cargo: build failed\n"),
        "error: bad source\ncargo: build failed"
    );
    assert_eq!(failure_diagnostics(b"", b"cargo failed"), "cargo failed");
    assert_eq!(failure_diagnostics(stdout, b""), "error: bad source");
    assert_eq!(failure_diagnostics(b"", b""), "cargo failed without diagnostics");
}
