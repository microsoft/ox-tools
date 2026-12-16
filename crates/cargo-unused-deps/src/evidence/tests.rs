// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use super::{
    cargo_home_in, evidence_rustc_arg, evidence_rustc_args, failure_diagnostics, has_workspace_wrapper_config, wrapper, wrapper_command,
    wrapper_with,
};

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
#[cfg_attr(miri, ignore = "uses filesystem paths and attempts to spawn a missing compiler")]
fn compiler_wrapper_missing_and_invalid_executables_return_contextual_errors() {
    let missing = wrapper(&[]).expect_err("a missing compiler path is an error");
    assert!(
        missing.to_string().contains("rustc wrapper was invoked without a compiler path"),
        "{missing}"
    );
    let directory = tempfile::TempDir::new().expect("test workspace can be created");
    let absent = directory.path().join("not-an-executable").into_os_string();
    let failed = wrapper(&[absent]).expect_err("an absent executable is an error");
    assert!(
        failed.to_string().contains("failed to run rustc from the compile-evidence wrapper"),
        "{failed}"
    );
}

#[test]
fn compiler_wrapper_chains_an_existing_wrapper() {
    let rustc = OsString::from("rustc");
    let direct = wrapper_command(None, &rustc);
    assert_eq!(direct.get_program(), "rustc");
    assert_eq!(direct.get_args().count(), 0);

    let chained = wrapper_command(Some("sccache".into()), &rustc);
    assert_eq!(chained.get_program(), "sccache");
    assert_eq!(chained.get_args().collect::<Vec<_>>(), ["rustc"]);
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
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt as _;
    #[cfg(windows)]
    use std::os::windows::process::ExitStatusExt as _;

    for notification in ["unused-externs", "unused-externs-silent"] {
        for json_args in [
            vec![format!("--json={notification}")],
            vec!["--json".to_owned(), notification.to_owned()],
        ] {
            let mut compiler_args = vec![OsString::from("scripted-rustc"), "--cfg".into(), "custom_evidence".into()];
            compiler_args.extend(json_args.into_iter().map(OsString::from));
            compiler_args.extend(["--extern=dead=libdead.rlib".into(), "--extern=used=libused.rlib".into()]);
            let mut invoked = false;
            let code = wrapper_with(&compiler_args, None, |command| {
                invoked = true;
                assert_eq!(command.get_program(), "scripted-rustc");
                assert_eq!(
                    command.get_args().collect::<Vec<_>>(),
                    [
                        "--cfg",
                        "custom_evidence",
                        "--extern=dead=libdead.rlib",
                        "--extern=used=libused.rlib",
                        "--force-warn",
                        "unused_crate_dependencies",
                    ]
                );
                assert_eq!(command.get_envs().collect::<Vec<_>>(), [(OsStr::new(super::WRAPPER_VAR), None)]);
                Ok(super::ExitStatus::from_raw(0))
            })
            .expect("scripted compiler invocation succeeds");
            assert!(invoked, "the wrapper must invoke the scripted compiler");
            assert_eq!(code, super::ExitCode::SUCCESS);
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
