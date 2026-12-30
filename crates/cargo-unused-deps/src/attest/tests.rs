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
        &["-vhVCpanic=abort"],
        &["-Cpanic=unwind", "@flags"],
        &["--", "-Cpanic=unwind"],
    ] {
        let args = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        assert!(panic_option(&args).is_err(), "{args:?}");
    }
}

#[test]
fn target_probe_cfg_excludes_the_preamble_but_keeps_cfg_after_the_delimiter() {
    // `___` plays three roles here: the Unix bin filename, the crate-name delimiter after the
    // split debug info, and a cfg line after that delimiter, which must be retained.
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

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot create the probe log path on disk")]
fn accepted_probes_append_one_record_each_and_other_invocations_are_ignored() {
    let fixture = tempfile::tempdir().unwrap();
    let log = fixture.path().join("platforms.jsonl");
    record_probe(&["--version".into()], b"rustc 1.0.0\n", b"", &log).unwrap();
    assert!(!log.try_exists().unwrap());

    record_probe(
        &["-vV".into()],
        b"rustc 1.0.0\nhost: x86_64-unknown-linux-gnu\nrelease: 1.0.0\n",
        b"",
        &log,
    )
    .unwrap();
    let mut args = [
        "-",
        "--crate-name",
        "___",
        "--print=file-names",
        "--print=sysroot",
        "--print=split-debuginfo",
        "--print=crate-name",
        "--print=cfg",
        "--crate-type=bin",
    ]
    .map(str::to_owned)
    .to_vec();
    record_probe(&args, b"___\n/toolchain\noff\n___\nunix\n", b"", &log).unwrap();
    args.push("--target=aarch64-unknown-linux-gnu".into());
    record_probe(&args, b"___\n/toolchain\n___\ntarget_os=\"linux\"\n", b"", &log).unwrap();

    let records: Vec<PlatformProbe> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let [
        PlatformProbe::Host(host),
        PlatformProbe::Cfg {
            target: None,
            lines: native,
        },
        PlatformProbe::Cfg {
            target: Some(target),
            lines: cross,
        },
    ] = records.as_slice()
    else {
        panic!("unexpected probe records");
    };
    assert_eq!(host, "x86_64-unknown-linux-gnu");
    assert_eq!(native, &["unix"]);
    assert_eq!(target, "aarch64-unknown-linux-gnu");
    assert_eq!(cross, &["target_os=\"linux\""]);

    args[0] = "lib.rs".into();
    assert!(
        record_probe(&args, b"", b"", &log)
            .unwrap_err()
            .to_string()
            .contains("unsupported Cargo target-info")
    );
    let invalid = record_probe(&["-vV".into()], b"host: \xff\n", b"", &log).unwrap_err();
    assert!(invalid.to_string().contains("not UTF-8"), "{invalid}");
}

#[test]
fn option_values_accept_both_spellings_and_require_a_value() {
    let args = ["--target", "first", "--target=second", "--targets=other", "--target"].map(str::to_owned);
    assert!(
        values(&args, "--target")
            .unwrap_err()
            .to_string()
            .contains("compiler option --target has no value")
    );
    assert_eq!(values(&args[..4], "--target").unwrap(), ["first", "second"]);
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
fn diagnostic_stream_requires_forced_recognized_lint_and_identified_artifacts() {
    let forced = serde_json::json!({
        "$message_type": "diagnostic",
        "level": "warning",
        "code": {"code": LINT},
        "message": "extern crate `alias` is unused in crate `consumer`",
        "children": [
            {"level": "help", "message": "remove the dependency"},
            {"level": "note", "message": "requested on the command line with `--force-warn unused-crate-dependencies`"}
        ]
    });
    let mut unforced = forced.clone();
    unforced["children"][1]["level"] = "help".into();
    let mut renamed = forced.clone();
    renamed["children"][1]["message"] = "`#[warn(unused_crate_dependencies)]` on by default".into();
    for diagnostic in [&unforced, &renamed] {
        let error = diagnostic_stream(diagnostic.to_string().as_bytes()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("missing forced-lint diagnostic attestation for unused_crate_dependencies"),
            "{error}"
        );
    }
    let mut bad_consumer = forced.clone();
    bad_consumer["message"] = "extern crate `alias` is unused in crate `bad-consumer`".into();
    let mut duplicate = forced.to_string();
    duplicate.push('\n');
    duplicate.push_str(&forced.to_string());
    for input in [bad_consumer.to_string(), duplicate] {
        let error = diagnostic_stream(input.as_bytes()).unwrap_err();
        assert!(
            error.to_string().contains("invalid unused_crate_dependencies diagnostic"),
            "{error}"
        );
    }

    for spelling in [
        "unknown lint: `unused_crate_dependencies`",
        "unknown lint: `unused-crate-dependencies`",
    ] {
        let unknown = serde_json::json!({"$message_type": "diagnostic", "code": {"code": "unknown_lints"}, "message": spelling});
        let error = diagnostic_stream(unknown.to_string().as_bytes()).unwrap_err();
        assert!(error.to_string().contains("did not recognize unused_crate_dependencies"), "{error}");
    }
    let ignored = [
        serde_json::json!({"$message_type": "diagnostic", "code": {"code": "unknown_lints"}, "message": "unknown lint: `other`"}),
        serde_json::json!({"$message_type": "diagnostic", "code": null, "message": "unused import"}),
        serde_json::json!({"$message_type": "future_incompat", "future_incompat_report": []}),
        serde_json::json!({"$message_type": "artifact", "artifact": "consumer.rmeta", "emit": "metadata"}),
    ]
    .map(|message| message.to_string())
    .join("\n");
    let stream = diagnostic_stream(ignored.as_bytes()).unwrap();
    assert!(stream.unused.is_empty());
    assert_eq!(stream.artifacts, BTreeSet::from(["consumer.rmeta".into()]));

    let error = diagnostic_stream(br#"{"$message_type":"artifact","emit":"metadata"}"#).unwrap_err();
    assert!(
        error.to_string().contains("rustc artifact message did not identify its output"),
        "{error}"
    );
    let error = diagnostic_stream(b"\xff").unwrap_err();
    assert!(error.to_string().contains("rustc diagnostics are not UTF-8"), "{error}");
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
    let error = externs(&["--extern".to_owned()]).unwrap_err();
    assert!(error.to_string().contains("compiler option --extern has no value"), "{error}");
}

const PROBE_PRINTS: [&str; 5] = [
    "--print=file-names",
    "--print=sysroot",
    "--print=split-debuginfo",
    "--print=crate-name",
    "--print=cfg",
];

fn owned(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot inspect the probe log path on disk")]
fn target_info_probes_need_the_probe_crate_name_a_cfg_print_and_well_formed_options() {
    let fixture = tempfile::tempdir().unwrap();
    let log = fixture.path().join("platforms.jsonl");
    let stdout = b"___\n/toolchain\noff\n___\nunix\n";
    let probe = |extra: &[&str]| [owned(&["-", "--crate-name=___"]), owned(&PROBE_PRINTS), owned(extra)].concat();
    let renamed = [
        owned(&["-", "--crate-name=app"]),
        owned(&PROBE_PRINTS),
        owned(&["--crate-type=bin"]),
    ]
    .concat();
    record_probe(&renamed, stdout, b"", &log).unwrap();
    record_probe(&owned(&["-", "--crate-name=___", "--crate-type=bin"]), stdout, b"", &log).unwrap();
    assert!(!log.try_exists().unwrap());

    for (args, expected) in [
        (owned(&["--crate-name"]), "compiler option --crate-name has no value"),
        (owned(&["--crate-name=___", "--print"]), "compiler option --print has no value"),
        (probe(&["--target"]), "compiler option --target has no value"),
        (probe(&["--target="]), "empty Cargo target platform"),
        (probe(&["--crate-type"]), "compiler option --crate-type has no value"),
    ] {
        let error = record_probe(&args, stdout, b"", &log).unwrap_err();
        assert!(error.to_string().contains(expected), "{args:?}: {error}");
    }
    let error = record_probe(&probe(&["--crate-type=bin"]), b"\xff", b"", &log).unwrap_err();
    assert!(error.to_string().contains("Cargo compiler probe response is not UTF-8"), "{error}");
    let error = record_probe(&probe(&["--crate-type=bin"]), stdout, b"\xff", &log).unwrap_err();
    assert!(
        error.to_string().contains("Cargo target-info probe diagnostics are not UTF-8"),
        "{error}"
    );
    assert!(!log.try_exists().unwrap());
}

#[test]
fn target_probe_cfg_skips_filenames_only_for_crate_types_rustc_rejected() {
    for stderr in [
        b"note: crate type `bin` is supported\n".as_slice(),
        b"warning: dropping unsupported crate type `dylib`\n",
    ] {
        let error = target_probe_cfg(&["bin"], "___\n\n___\nunix\n", stderr).unwrap_err();
        assert!(error.to_string().contains("missing its sysroot"), "{error}");
    }
}

#[test]
fn panic_options_skip_unrelated_arguments_and_name_rejected_spellings() {
    for (args, expected) in [
        (&["--edition=2021", "-Cpanic=abort"][..], PanicStrategy::Abort),
        (&["-Copt-level=3", "-Cpanic=unwind"], PanicStrategy::Unwind),
    ] {
        assert_eq!(panic_option(&owned(args)).unwrap(), Some(expected), "{args:?}");
    }
    for (args, expected) in [
        (&["-gOCpanic=abort"][..], "unsupported bundled compiler panic option"),
        (&["-gC", "panic=unwind"], "unsupported bundled compiler panic option"),
        (&["--codegen="], "malformed compiler codegen option"),
    ] {
        let error = panic_option(&owned(args)).unwrap_err();
        assert!(error.to_string().contains(expected), "{args:?}: {error}");
    }
}

#[test]
fn suite_records_need_a_type_and_reject_only_truncated_suite_or_test_events() {
    let suite = RecordStream::Suite;
    assert!(suite.record(r#"{"event":"started"}"#).unwrap().is_none());
    assert!(suite.record(r#"{"type":"bench","event":"started"}"#).unwrap().is_some());
    for truncated in [r#"{"type":"suite","#, r#"{ "type" : "test","#] {
        let error = suite.record(truncated).unwrap_err();
        assert!(error.to_string().contains("invalid rustdoc test event"), "{error}");
    }
    assert!(suite.record(r#"{"type":"bench","#).unwrap().is_none());
}

#[test]
fn diagnostic_stream_rejects_invalid_aliases_and_ignores_other_lints_mentioning_the_lint() {
    let message = serde_json::json!({
        "$message_type": "diagnostic",
        "level": "warning",
        "code": {"code": LINT},
        "message": "extern crate `bad-alias` is unused in crate `consumer`",
        "children": [{
            "level": "note",
            "message": "requested on the command line with `--force-warn unused-crate-dependencies`"
        }]
    });
    let error = diagnostic_stream(message.to_string().as_bytes()).unwrap_err();
    assert!(
        error.to_string().contains("invalid unused_crate_dependencies diagnostic"),
        "{error}"
    );
    let other = serde_json::json!({
        "$message_type": "diagnostic",
        "code": {"code": "dead_code"},
        "message": "unrelated note about unused_crate_dependencies"
    });
    let stream = diagnostic_stream(other.to_string().as_bytes()).unwrap();
    assert!(stream.unused.is_empty() && stream.artifacts.is_empty());
}

#[test]
#[cfg_attr(miri, ignore = "Miri cannot spawn processes")]
fn compiler_wrapper_reports_launch_failures_and_forwards_non_compilations() {
    let capture = tempfile::tempdir().unwrap();
    // `command` is just a readily available child that succeeds; `args` models the separate rustc
    // invocation that `run_compiler` classifies.
    let run = |program: &str, args: &[&str]| {
        let mut command = Command::new(program);
        command.arg("--version");
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        run_compiler(command, &args, capture.path())
    };
    let error = run("cargo-unused-deps-missing-compiler", &[]).unwrap_err();
    assert!(
        error.to_string().contains("failed to run rustc for compiler attestation"),
        "{error}"
    );
    let cargo = env!("CARGO");
    for args in [
        &["--print", "cfg", "--crate-name", "app"][..],
        &["--print=cfg", "--crate-name=app"],
        &["-"],
    ] {
        assert!(run(cargo, args).unwrap() == ExitCode::SUCCESS, "{args:?}");
    }
    for (args, expected) in [
        (&["--crate-name"][..], "compiler option --crate-name has no value"),
        (&["--crate-name=app", "@args"], "opaque rustc response file"),
        (&["--crate-name=app", "--extern"], "compiler option --extern has no value"),
        (&["--crate-name=app"], "lacks an output attestation"),
    ] {
        let error = run(cargo, args).unwrap_err();
        assert!(error.to_string().contains(expected), "{args:?}: {error}");
    }
    assert_eq!(std::fs::read_dir(capture.path()).unwrap().count(), 0);
}

/// Outcome of attesting a simulated completed compiler child.
struct Attested {
    result: Result<ExitCode>,
    /// Forwarding attempts, counted even when forwarding is configured to fail.
    forwarded: usize,
    /// The last record passed to retention, kept even when retention is configured to fail.
    retained: Option<serde_json::Value>,
}

/// A simulated completed compiler child whose environment, working directory, forwarding and
/// retention boundaries are injected.
#[derive(Clone, Copy)]
struct Compiler<'a> {
    status: std::process::ExitStatus,
    stdout: &'a [u8],
    stderr: &'a [u8],
    probes: Option<&'a Path>,
    manifest_dir: Option<&'a str>,
    cwd: Option<&'a str>,
    forward_fails: bool,
    retain_fails: bool,
}

impl Default for Compiler<'_> {
    fn default() -> Self {
        Self {
            status: std::process::ExitStatus::default(),
            stdout: b"",
            stderr: b"",
            probes: None,
            manifest_dir: Some("crate"),
            cwd: Some("work"),
            forward_fails: false,
            retain_fails: false,
        }
    }
}

impl Compiler<'_> {
    fn attest(&self, args: &[&str]) -> Attested {
        let output = Output {
            status: self.status,
            stdout: self.stdout.to_vec(),
            stderr: self.stderr.to_vec(),
        };
        let arguments: Vec<OsString> = args.iter().map(OsString::from).collect();
        let mut forwarded = 0;
        let mut retained = None;
        let result = attest_output(
            &output,
            &arguments,
            |key| match key {
                PLATFORM_PROBE_VAR => self.probes.map(OsString::from),
                "CARGO_MANIFEST_DIR" => self.manifest_dir.map(OsString::from),
                _ => None,
            },
            || self.cwd.map(PathBuf::from).ok_or_else(|| std::io::Error::other("cwd removed")),
            || {
                forwarded += 1;
                if self.forward_fails {
                    ohno::bail!("forwarding closed");
                }
                Ok(())
            },
            |record| {
                retained = Some(serde_json::to_value(record).unwrap());
                if self.retain_fails {
                    ohno::bail!("capture full");
                }
                Ok(())
            },
        );
        Attested {
            result,
            forwarded,
            retained,
        }
    }
}

const ATTESTED: &[u8] = br#"{"$message_type":"artifact","artifact":"consumer.d","emit":"dep-info"}
{"$message_type":"unused_extern","lint_level":"force-warn","unused_extern_names":["alias"]}"#;

#[track_caller]
fn assert_fails(attested: &Attested, expected: &str) {
    let error = attested.result.as_ref().unwrap_err();
    assert!(error.to_string().contains(expected), "{error}");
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

#[test]
#[cfg(any(unix, windows))]
fn compiler_output_forwards_failed_compilations_with_their_exit_code() {
    let failed = Compiler {
        status: exit_status(3),
        ..Compiler::default()
    };
    let attested = failed.attest(&["--crate-name=app", "@args"]);
    assert_eq!(attested.result.unwrap(), ExitCode::from(3));
    assert_eq!(attested.forwarded, 1);
    assert!(attested.retained.is_none());
    let closed = Compiler {
        forward_fails: true,
        ..failed
    };
    assert_fails(&closed.attest(&[]), "forwarding closed");
}

#[test]
#[cfg(windows)]
fn compiler_output_reports_unrepresentable_exit_codes_as_failure() {
    use std::os::windows::process::ExitStatusExt as _;
    let failed = Compiler {
        status: std::process::ExitStatus::from_raw(300),
        ..Compiler::default()
    };
    assert_eq!(failed.attest(&[]).result.unwrap(), ExitCode::FAILURE);
}

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot create the probe log on disk")]
fn compiler_output_records_platform_probes_before_forwarding() {
    let fixture = tempfile::tempdir().unwrap();
    let log = fixture.path().join("platforms.jsonl");
    let probe = Compiler {
        stdout: b"rustc 1.0.0\nhost: x86_64-unknown-linux-gnu\n",
        probes: Some(&log),
        ..Compiler::default()
    };
    let attested = probe.attest(&["-vV"]);
    assert_eq!(attested.result.unwrap(), ExitCode::SUCCESS);
    assert_eq!(attested.forwarded, 1);
    assert!(attested.retained.is_none());
    assert!(std::fs::read_to_string(&log).unwrap().contains("x86_64-unknown-linux-gnu"));

    let closed = Compiler {
        forward_fails: true,
        ..probe
    };
    assert_fails(&closed.attest(&["-vV"]), "forwarding closed");
    let rejected = Compiler { stdout: b"", ..closed };
    let attested = rejected.attest(&["-vV"]);
    assert_fails(&attested, "did not identify one host");
    assert_eq!(attested.forwarded, 0);
}

#[test]
fn compiler_output_forwards_queries_without_attesting_them() {
    for args in [
        &["--print", "cfg", "--crate-name", "app"][..],
        &["--crate-name=app", "--print=cfg"],
        &["-"],
    ] {
        let attested = Compiler::default().attest(args);
        assert!(attested.result.unwrap() == ExitCode::SUCCESS, "{args:?}");
        assert_eq!(attested.forwarded, 1, "{args:?}");
        assert!(attested.retained.is_none(), "{args:?}");
        let closed = Compiler {
            forward_fails: true,
            ..Compiler::default()
        };
        assert_fails(&closed.attest(args), "forwarding closed");
    }
}

#[test]
fn compiler_output_rejects_unattestable_compilations_before_forwarding() {
    let cases: [(Compiler<'_>, &[&str], &str); 4] = [
        (Compiler::default(), &["--crate-name"], "compiler option --crate-name has no value"),
        (Compiler::default(), &["--crate-name=app", "@args"], "opaque rustc response file"),
        (
            Compiler {
                stderr: b"\xff",
                ..Compiler::default()
            },
            &["--crate-name=app"],
            "rustc diagnostics are not UTF-8",
        ),
        (
            Compiler {
                stderr: ATTESTED,
                cwd: None,
                ..Compiler::default()
            },
            &["--crate-name=app"],
            "cannot resolve compiler working directory",
        ),
    ];
    for (compiler, args, expected) in cases {
        let attested = compiler.attest(args);
        assert_fails(&attested, expected);
        assert_eq!(attested.forwarded, 0, "{args:?}");
        assert!(attested.retained.is_none(), "{args:?}");
    }
}

#[test]
fn compiler_output_requires_outputs_bound_unused_externs_and_a_manifest_dir() {
    let attested = Compiler::default().attest(&["--crate-name=app"]);
    assert_fails(&attested, "lacks an output attestation");
    assert_eq!(attested.forwarded, 1);
    let compiled = Compiler {
        stderr: ATTESTED,
        ..Compiler::default()
    };
    for (compiler, args, expected) in [
        (
            &compiled,
            &["--crate-name=app", "--extern=other=libother.rlib"][..],
            "unbound extern",
        ),
        (
            &compiled,
            &["--crate-name=app", "--extern"],
            "compiler option --extern has no value",
        ),
        (
            &Compiler {
                manifest_dir: None,
                stderr: ATTESTED,
                ..Compiler::default()
            },
            &["--crate-name=app", "--extern=alias=liba.rlib"],
            "missing CARGO_MANIFEST_DIR",
        ),
    ] {
        let attested = compiler.attest(args);
        assert_fails(&attested, expected);
        assert!(attested.retained.is_none(), "{args:?}");
    }
}

#[test]
fn compiler_output_retains_the_attested_invocation_after_forwarding() {
    let args = ["--crate-name=app", "--extern=alias=liba.rlib"];
    let compiled = Compiler {
        stderr: ATTESTED,
        ..Compiler::default()
    };
    let attested = compiled.attest(&args);
    assert_eq!(attested.result.unwrap(), ExitCode::SUCCESS);
    assert_eq!(attested.forwarded, 1);
    assert_eq!(
        attested.retained.unwrap(),
        serde_json::json!({
            "manifest_dir": "crate",
            "cwd": "work",
            "args": args,
            "outputs": ["consumer.d"],
            "unused": ["alias"],
        })
    );
    let full = Compiler {
        retain_fails: true,
        ..compiled
    };
    assert_fails(&full.attest(&args), "capture full");
    let closed = Compiler {
        forward_fails: true,
        ..full
    };
    let attested = closed.attest(&args);
    assert_fails(&attested, "forwarding closed");
    assert!(attested.retained.is_none());
}

#[test]
#[cfg(any(unix, windows))]
#[cfg_attr(miri, ignore = "Miri cannot spawn processes")]
fn compiler_wrapper_rejects_non_unicode_arguments() {
    #[cfg(unix)]
    let invalid = {
        use std::os::unix::ffi::OsStringExt as _;
        OsString::from_vec(vec![0xff])
    };
    #[cfg(windows)]
    let invalid = {
        use std::os::windows::ffi::OsStringExt as _;
        OsString::from_wide(&[0xD800])
    };
    let capture = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO"));
    command.arg("--version");
    let error = run_compiler(command, &[invalid], capture.path()).unwrap_err();
    assert!(error.to_string().contains("non-Unicode rustc argument"), "{error}");
}

struct ClosedStream;

impl std::io::Write for ClosedStream {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("stream closed"))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn forwarding_relays_both_streams_and_names_the_stream_that_failed() {
    let output = Output {
        status: std::process::ExitStatus::default(),
        stdout: b"out".to_vec(),
        stderr: b"err".to_vec(),
    };
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    forward_output(&output, &mut stdout, &mut stderr).unwrap();
    assert_eq!((stdout.as_slice(), stderr.as_slice()), (&b"out"[..], &b"err"[..]));
    let error = forward_output(&output, &mut ClosedStream, &mut Vec::new()).unwrap_err();
    assert!(error.to_string().contains("failed to forward rustc stdout"), "{error}");
    let error = forward_output(&output, &mut Vec::new(), &mut ClosedStream).unwrap_err();
    assert!(error.to_string().contains("failed to forward rustc stderr"), "{error}");
}

#[test]
#[cfg(any(unix, windows))]
fn retained_attestations_decode_and_unwritable_records_fail() {
    #[cfg(unix)]
    let invalid = {
        use std::os::unix::ffi::OsStringExt as _;
        OsString::from_vec(vec![0xff])
    };
    #[cfg(windows)]
    let invalid = {
        use std::os::windows::ffi::OsStringExt as _;
        OsString::from_wide(&[0xD800])
    };
    let capture = tempfile::tempdir().unwrap();
    let mut record: Invocation = serde_json::from_value(serde_json::json!({
        "manifest_dir": "crate", "cwd": "work", "args": ["--crate-name=app"], "outputs": ["app.d"], "unused": ["alias"],
    }))
    .unwrap();
    retain(&record, capture.path()).unwrap();
    let retained: Vec<_> = std::fs::read_dir(capture.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    let [path] = retained.as_slice() else {
        panic!("expected one retained attestation: {retained:?}");
    };
    let decoded: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(decoded, serde_json::to_value(&record).unwrap());

    record.manifest_dir = PathBuf::from(invalid);
    let error = retain(&record, capture.path()).unwrap_err();
    assert!(error.to_string().contains("cannot write compiler attestation"), "{error}");
    assert_eq!(
        std::fs::read_dir(capture.path()).unwrap().count(),
        1,
        "a failed record must not be retained"
    );
}
