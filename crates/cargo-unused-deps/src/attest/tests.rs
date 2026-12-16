// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

#[test]
fn panic_options_require_supported_spelling_and_agreement() {
    for (args, expected) in [
        (&["-C", "panic=abort"][..], Some(PanicStrategy::Abort)),
        (&["-Cpanic=unwind"], Some(PanicStrategy::Unwind)),
        (&["--codegen", "panic=abort"], Some(PanicStrategy::Abort)),
        (&["--codegen=panic=unwind"], Some(PanicStrategy::Unwind)),
        (&["-Cpanic=unwind", "--codegen", "panic=unwind"], Some(PanicStrategy::Unwind)),
        (&["-Cpanic-in-drop=abort", "-C", "link-arg=panic=abort"], None),
    ] {
        let args = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        assert_eq!(panic_option(&args).unwrap(), expected, "{args:?}");
    }
    for args in [
        &["-C", "panic=abort", "--codegen=panic=unwind"][..],
        &["--codegen=panic=unwind", "-Cpanic=abort"],
        &["-C"],
        &["--codegen", "--test"],
        &["-C", "panic"],
        &["--codegen=panic="],
        &["-Cpanic=immediate-abort"],
        &["-C=panic=abort"],
        &["-gOCpanic=abort"],
        &["-gC", "panic=unwind"],
        &["-Cpanic=unwind", "@flags"],
        &["--", "-Cpanic=unwind"],
    ] {
        let args = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        assert!(panic_option(&args).is_err(), "{args:?}");
    }
}

#[test]
fn target_probe_cfg_excludes_the_preamble_but_keeps_cfg_after_the_delimiter() {
    for (bin, sysroot) in [("___", "/toolchain"), ("___.exe", r"C:\toolchain")] {
        let stdout = format!("{bin}\nlib___.rlib\n{sysroot}\noff\npacked\n___\nunix\nproc_macro\n___\ntarget_os=\"linux\"\n");
        let cfg = target_probe_cfg(&["bin", "rlib"], &stdout, b"").unwrap();
        assert_eq!(cfg, ["unix", "___", "target_os=\"linux\""]);
    }
}

#[test]
fn target_probe_cfg_consumes_no_filename_for_unsupported_or_unknown_crate_types() {
    let stdout = "___.wasm\nlib___.rlib\n/toolchain\noff\n___\ntarget_arch=\"wasm32\"\n";
    let stderr = b"warning: dropping unsupported crate type `dylib` for target `wasm32-unknown-unknown`\n\
                   warning: unknown crate type `custom`\n";
    let cfg = target_probe_cfg(&["bin", "dylib", "rlib", "custom"], stdout, stderr).unwrap();
    assert_eq!(cfg, ["target_arch=\"wasm32\""]);
}

#[test]
fn target_probe_cfg_rejects_missing_delimiters_and_malformed_cfg() {
    for (stdout, diagnostic) in [
        ("___\nlib___.rlib\n/toolchain\noff\nunix\n", "missing its crate-name delimiter"),
        ("___\nlib___.rlib\n/toolchain\noff\n___\ninvalid cfg\n", "unsupported rustc cfg"),
    ] {
        let err = target_probe_cfg(&["bin", "rlib"], stdout, b"").unwrap_err();
        assert!(err.to_string().contains(diagnostic), "{err}");
    }
}

#[test]
fn compiler_probes_reject_incomplete_or_invalid_external_responses() {
    let root = Path::new(if cfg!(windows) { r"C:\fixture" } else { "/fixture" });
    assert_invalid_probes(&root.join("platforms.jsonl"));
}

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot inspect or create the probe log path on disk")]
fn rejected_probes_leave_no_log_and_unwritable_logs_report_failure() {
    let fixture = tempfile::tempdir().unwrap();
    let log = fixture.path().join("platforms.jsonl");
    assert_invalid_probes(&log);
    assert!(!log.try_exists().unwrap());
    std::fs::create_dir(&log).unwrap();
    assert!(
        record_probe(&["-vV".into()], b"host: x86_64-unknown-linux-gnu\n", b"", &log)
            .unwrap_err()
            .to_string()
            .contains("cannot retain")
    );
}

fn assert_invalid_probes(log: &Path) {
    for output in [b"host: x86_64\nhost: aarch64\n".as_slice(), b"host: invalid host\n", b"host: \n"] {
        assert!(
            record_probe(&["-vV".into()], output, b"", log)
                .unwrap_err()
                .to_string()
                .contains("host")
        );
    }
    let args = ["-", "--crate-name=___", "--print=cfg"].map(str::to_owned);
    assert!(
        record_probe(&args, b"", b"", log)
            .unwrap_err()
            .to_string()
            .contains("unsupported Cargo target-info")
    );
    let mut args = [
        "-",
        "--crate-name=___",
        "--print=file-names",
        "--print=sysroot",
        "--print=split-debuginfo",
        "--print=crate-name",
        "--print=cfg",
        "--crate-type=bin",
    ]
    .map(str::to_owned)
    .to_vec();
    for (output, diagnostic) in [
        ("wrong filename\n/toolchain\n___\nunix\n", "missing a filename"),
        ("___\n\n___\nunix\n", "missing its sysroot"),
    ] {
        assert!(
            record_probe(&args, output.as_bytes(), b"", log)
                .unwrap_err()
                .to_string()
                .contains(diagnostic)
        );
    }
    args.extend([
        "--target=x86_64-unknown-linux-gnu".to_owned(),
        "--target=aarch64-unknown-linux-gnu".to_owned(),
    ]);
    assert!(
        record_probe(&args, b"", b"", log)
            .unwrap_err()
            .to_string()
            .contains("multiple --target")
    );
}

#[test]
fn captures_only_forced_lint_with_supported_shape() {
    let message = serde_json::json!({
        "$message_type": "diagnostic",
        "level": "warning",
        "code": {"code": LINT},
        "message": "extern crate `alias` is unused in crate `consumer`",
        "children": [{
            "level": "note",
            "message": "requested on the command line with `--force-warn unused-crate-dependencies`"
        }]
    });
    assert_eq!(
        diagnostic_stream(message.to_string().as_bytes()).unwrap().unused,
        BTreeSet::from(["alias".to_owned()])
    );
    for (field, value, expected) in [
        (
            "message",
            "unrecognized warning",
            "unsupported unused_crate_dependencies diagnostic message",
        ),
        ("level", "error", "invalid unused_crate_dependencies diagnostic for alias"),
    ] {
        let mut malformed = message.clone();
        malformed[field] = value.into();
        let error = diagnostic_stream(malformed.to_string().as_bytes()).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
    let error = diagnostic_stream(b"{\"$message_type\":").unwrap_err();
    assert!(error.to_string().contains("invalid rustc JSON diagnostic stream"), "{error}");
}

#[test]
fn unused_extern_summaries_keep_artifacts_and_attest_only_listed_aliases() {
    let artifact = r#"{"$message_type":"artifact","artifact":"consumer.d","emit":"dep-info"}"#;
    for level in ["expect", "warn", "force-warn", "deny", "forbid"] {
        let input = format!("{artifact}\n{{\"$message_type\":\"unused_extern\",\"lint_level\":\"{level}\",\"unused_extern_names\":[]}}");
        let stream = diagnostic_stream(input.as_bytes()).unwrap();
        assert!(stream.unused.is_empty());
        assert_eq!(stream.artifacts, BTreeSet::from(["consumer.d".into()]));
    }

    let summary = br#"{"$message_type":"unused_extern","lint_level":"force-warn","unused_extern_names":["first","second_alias"]}"#;
    let stream = diagnostic_stream(summary).unwrap();
    assert_eq!(stream.unused, BTreeSet::from(["first".into(), "second_alias".into()]));
}

#[test]
fn rejects_invalid_unused_extern_summaries_and_unknown_messages() {
    let level = "invalid lint level in rustc unused_extern summary";
    let list = "rustc unused_extern summary did not identify its alias list";
    let alias = "invalid alias in rustc unused_extern summary";
    let unsupported = "unsupported message in rustc diagnostic stream";
    for (input, expected) in [
        (r#"{"$message_type":"unused_extern","unused_extern_names":[]}"#, level),
        (
            r#"{"$message_type":"unused_extern","lint_level":1,"unused_extern_names":[]}"#,
            level,
        ),
        (
            r#"{"$message_type":"unused_extern","lint_level":"allow","unused_extern_names":[]}"#,
            level,
        ),
        (r#"{"$message_type":"unused_extern","lint_level":"warn"}"#, list),
        (
            r#"{"$message_type":"unused_extern","lint_level":"warn","unused_extern_names":"alias"}"#,
            list,
        ),
        (
            r#"{"$message_type":"unused_extern","lint_level":"force-warn","unused_extern_names":[1]}"#,
            alias,
        ),
        (
            r#"{"$message_type":"unused_extern","lint_level":"force-warn","unused_extern_names":["a-b"]}"#,
            alias,
        ),
        (
            r#"{"$message_type":"unused_extern","lint_level":"force-warn","unused_extern_names":["alias","alias"]}"#,
            "duplicate alias in rustc unused_extern summary",
        ),
        (
            r#"{"$message_type":"unused_extern","lint_level":"warn","unused_extern_names":["alias"]}"#,
            "missing forced-lint diagnostic attestation for unused_crate_dependencies",
        ),
        (
            r#"{"$message_type":"unused_externs","lint_level":"force-warn","unused_extern_names":[]}"#,
            unsupported,
        ),
        (r#"{"message":"macro","$message_type":null}"#, unsupported),
    ] {
        let error = diagnostic_stream(input.as_bytes()).unwrap_err();
        assert!(error.to_string().contains(expected), "{input}: {error}");
    }
}

#[test]
fn compiler_stream_ignores_noise_but_rejects_truncated_protocol_records() {
    let artifact = r#"{"$message_type":"artifact","artifact":"consumer.d","emit":"dep-info"}"#;
    let summary = r#"{"$message_type":"unused_extern","lint_level":"force-warn","unused_extern_names":["unused_alias"]}"#;
    let noise = [
        "",
        "macro progress",
        "{macro progress",
        r#"{"payload":{"$message_type":"unused_extern"}}"#,
        r#"{"artifact":"forged.d","emit":"dep-info"}"#,
        r#""$message_type""#,
        r#"[{"$message_type":"artifact"}]"#,
    ]
    .join("\r\n");
    let stream = diagnostic_stream(format!("{noise}\r\n{artifact}\n{noise}\n{summary}").as_bytes()).unwrap();
    assert_eq!(stream.unused, BTreeSet::from(["unused_alias".into()]));
    assert_eq!(stream.artifacts, BTreeSet::from(["consumer.d".into()]));
    let error = diagnostic_stream(format!("{artifact}\n \t{{ \"$message_type\":\"unused_extern\",\n{summary}").as_bytes()).unwrap_err();
    assert!(error.to_string().contains("invalid rustc JSON diagnostic stream"), "{error}");
    let stream = diagnostic_stream(format!("{noise}\n{summary}").as_bytes()).unwrap();
    assert!(stream.artifacts.is_empty());
}

#[test]
fn rejects_repeated_or_mixed_unused_extern_summaries_even_when_empty() {
    let summary = r#"{"$message_type":"unused_extern","lint_level":"force-warn","unused_extern_names":[]}"#;
    let diagnostic = serde_json::json!({
        "$message_type": "diagnostic",
        "level": "warning",
        "code": {"code": LINT},
        "message": "extern crate `alias` is unused in crate `consumer`",
        "children": [{
            "level": "note",
            "message": "requested on the command line with `--force-warn unused-crate-dependencies`"
        }]
    })
    .to_string();
    for (first, second) in [(summary, summary), (summary, &diagnostic), (&diagnostic, summary)] {
        let input = format!("{first}\n{second}");
        let error = diagnostic_stream(input.as_bytes()).unwrap_err();
        assert!(error.to_string().contains("repeated or mixed"), "{error}");
    }
}

#[test]
fn folds_extern_occurrences_without_losing_paths_or_effective_modifiers() {
    let args = [
        "--extern=noprelude,priv:alias=first",
        "--extern",
        "noprelude,priv:alias=first",
        "--extern=noprelude,nounused:alias=second",
        "--extern=noprelude:kept=first",
        "--extern=noprelude:kept",
    ];
    let slots = externs(&args.map(str::to_owned)).unwrap();
    assert_eq!(slots["alias"].paths, BTreeSet::from(["first".into(), "second".into()]));
    assert_eq!(
        slots["alias"].modifiers,
        BTreeSet::from(["priv".into(), "nounused".into(), "noprelude".into()])
    );
    assert_eq!(slots["kept"].modifiers, BTreeSet::from(["noprelude".into()]));

    let mut args = args.map(str::to_owned).to_vec();
    args.extend(["--extern=force:alias".into(), "--extern=noprelude:alias".into()]);
    let folded = externs(&args).unwrap();
    assert_eq!(folded["alias"].paths, slots["alias"].paths);
    assert_eq!(
        folded["alias"].modifiers,
        BTreeSet::from(["priv".into(), "nounused".into(), "force".into()])
    );
}

#[test]
fn rejects_invalid_extern_occurrences_even_when_another_occurrence_is_valid() {
    for (invalid, diagnostic) in [
        ("--extern=:alias=first", "unsupported extern modifier"),
        ("--extern=priv,,nounused:alias=first", "unsupported extern modifier"),
        ("--extern=noprelude,unknown:alias=first", "unsupported extern modifier"),
        ("--extern=noprelude:alias", "requires an explicit path"),
        ("--extern=alias=", "malformed compiler extern slot"),
        ("--extern=bad-alias=first", "malformed compiler extern slot"),
    ] {
        let args = [invalid, "--extern=alias=first"].map(str::to_owned);
        let error = externs(&args).unwrap_err();
        assert!(error.to_string().contains(diagnostic), "{error}");
    }
}
