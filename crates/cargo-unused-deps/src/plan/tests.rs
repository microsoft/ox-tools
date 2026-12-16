// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;
use crate::edges::{Declaration, Kind, Resolution};

const NATIVE: &str = "aarch64-pc-windows-msvc";

#[test]
fn check_build_directories_are_isolated_by_phase() {
    let root = Path::new(r#"evidence "quoted"\separator"#);
    let recipe = Recipe {
        manifest: Path::new("Cargo.toml"),
        selectors: &[],
        locked: false,
        split_debuginfo: None,
    };
    for (phase, name) in [(Phase::Plain, "plain"), (Phase::AllTargets, "all-targets")] {
        let target = root.join(name);
        let mut command = recipe.command(phase);
        isolate_cargo_build(&mut command, &target).unwrap();
        let args: Vec<_> = command.get_args().collect();
        let [.., target_flag, target_arg, config_flag, config] = args.as_slice() else {
            panic!("expected target and config arguments: {args:?}");
        };
        assert_eq!(*target_flag, "--target-dir");
        assert_eq!(*target_arg, target.as_os_str());
        assert_eq!(*config_flag, "--config");
        let config = config.to_str().unwrap().parse::<toml_edit::DocumentMut>().unwrap();
        assert_eq!(config["build"]["build-dir"].as_str(), root.join(name).join("build").to_str());
    }
}

#[cfg(all(windows, not(miri)))]
#[test]
fn compile_evidence_uses_safe_windows_cargo_path_spellings() {
    use std::ffi::OsStr;

    let volume_manifest = r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\ws\Cargo.toml";
    for (manifest, expected) in [
        (r"C:\ws\Cargo.toml", r"C:\ws\Cargo.toml"),
        (r"\\?\C:\ws\Cargo.toml", r"C:\ws\Cargo.toml"),
        (volume_manifest, volume_manifest),
    ] {
        let recipe = Recipe {
            manifest: Path::new(manifest),
            selectors: &[],
            locked: false,
            split_debuginfo: None,
        };
        for phase in [Phase::Plain, Phase::AllTargets] {
            let command = recipe.command(phase);
            let args: Vec<_> = command.get_args().collect();
            assert!(
                args.windows(2)
                    .any(|pair| pair == [OsStr::new("--manifest-path"), OsStr::new(expected)])
            );
            assert_eq!(args.contains(&OsStr::new("--all-targets")), phase == Phase::AllTargets);
        }
    }
}

#[test]
fn artifact_stream_distinguishes_text_diagnostics_and_artifacts() {
    let messages = br#"macro stdout
{"reason":"compiler-message","message":{"message":"a warning"}}
{"reason":"compiler-artifact","package_id":"fixture","manifest_path":"Cargo.toml","target":{"kind":["lib"],"name":"fixture","src_path":"src/lib.rs","test":false},"profile":{"test":false},"features":[],"filenames":["libfixture.rmeta"],"fresh":false}
{"reason":"compiler-artifact" is just text
{"reason":["compiler-artifact"]}
{"nested":{"reason":"compiler-artifact"}}
"#;
    let parsed = artifacts(messages).unwrap();
    let [artifact] = parsed.as_slice() else {
        panic!("expected exactly the fixture artifact");
    };
    assert_eq!(artifact.package_id, "fixture");
    assert_eq!(artifact.filenames, [PathBuf::from("libfixture.rmeta")]);
    let invalid = artifacts(br#"{"reason":"compiler-artifact","package_id":false}"#);
    assert!(invalid.err().unwrap().to_string().contains("malformed Cargo artifact"));
}

#[test]
fn compiler_platform_probes_keep_final_cfg_and_reject_mismatched_unit_kind() {
    let probes = [
        attest::PlatformProbe::Host(NATIVE.into()),
        attest::PlatformProbe::Cfg {
            target: None,
            lines: vec!["host_only".into()],
        },
        attest::PlatformProbe::Cfg {
            target: Some(NATIVE.into()),
            lines: vec!["initial_target".into()],
        },
        attest::PlatformProbe::Cfg {
            target: Some(NATIVE.into()),
            lines: vec!["final_target".into()],
        },
    ];
    let log = probes
        .iter()
        .map(|probe| serde_json::to_string(probe).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    let platforms = read_platforms(&log).unwrap();
    assert_eq!(
        platform_context(&platforms, None).unwrap().cfg,
        ["host_only".parse::<cargo_platform::Cfg>().unwrap()]
    );
    assert_eq!(
        platform_context(&platforms, Some(NATIVE)).unwrap().cfg,
        ["final_target".parse::<cargo_platform::Cfg>().unwrap()]
    );
    assert!(platform_context(&platforms, Some("x86_64-unknown-linux-gnu")).is_err());
    assert!(!compiler_platform_matches(&[format!("--target={NATIVE}")], None).unwrap());
    assert!(!compiler_platform_matches(&[], Some(NATIVE)).unwrap());
    assert!(compiler_platform_matches(&[format!("--target={NATIVE}")], Some(NATIVE)).unwrap());
    for target in [".json", NATIVE] {
        assert_eq!(platform_key(Some(target)).unwrap().as_deref(), Some(target));
    }
    assert!(platform_key(Some("")).unwrap_err().to_string().contains("empty Cargo target"));
}

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot canonicalize and remove real target JSON files")]
fn custom_target_probes_use_the_stem_of_the_final_json_component() {
    let fixture = tempfile::tempdir().unwrap();
    for (name, tuple) in [("target.JSON", "target"), ("target.preview.json", "target.preview")] {
        let path = fixture.path().join(name);
        fs::write(&path, "{}").unwrap();
        let target = platform_key(path.to_str()).unwrap();
        let probes = [
            attest::PlatformProbe::Host(NATIVE.into()),
            attest::PlatformProbe::Cfg {
                target: None,
                lines: vec!["host_only".into()],
            },
            attest::PlatformProbe::Cfg {
                target,
                lines: vec!["custom_only".into()],
            },
        ];
        let log = probes
            .iter()
            .map(|probe| serde_json::to_string(probe).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        let platforms = read_platforms(&log).unwrap();
        let context = platform_context(&platforms, path.to_str()).unwrap();
        assert_eq!(context.tuple, tuple);
        assert_eq!(context.cfg, ["custom_only".parse::<cargo_platform::Cfg>().unwrap()]);
        fs::remove_file(&path).unwrap();
        assert!(
            platform_context(&platforms, path.to_str())
                .err()
                .unwrap()
                .to_string()
                .contains("cannot resolve")
        );
    }
}

#[test]
fn portable_paths_normalize_native_separators_without_confusing_unix_file_names() {
    let root = Path::new(if cfg!(windows) { r"C:\fixture" } else { "/fixture" });
    #[cfg(windows)]
    let nested = root.join(r"src\lib.rs");
    #[cfg(not(windows))]
    let nested = root.join("src").join("lib.rs");
    assert_eq!(portable_path(root, &nested).unwrap(), "src/lib.rs");
    #[cfg(unix)]
    {
        let literal = root.join(r"src\lib.rs");
        assert!(portable_path(root, &literal).unwrap_err().to_string().contains("non-portable"));
        use std::os::unix::ffi::OsStrExt as _;
        let non_unicode = root.join(std::ffi::OsStr::from_bytes(b"nonunicode-\xff"));
        assert!(portable_path(root, &non_unicode).unwrap_err().to_string().contains("non-Unicode"));
    }
    assert!(
        portable_path(root, &root.join("..").join("elsewhere"))
            .unwrap_err()
            .to_string()
            .contains("cannot be represented")
    );
}

#[test]
fn emitted_kind_disambiguates_only_check_and_build_jobs() {
    for (args, check, build) in [
        (&["--emit=dep-info,metadata"][..], true, false),
        (&["--emit", "dep-info,metadata", "--emit=link=some.rmeta"], false, true),
        (&["--emit=metadata,unknown"], true, true),
        (&["--emit=metadata,link="], true, true),
        (&["--emit"], true, true),
        (&[], true, true),
    ] {
        let args = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        let mode = attest::emit_mode(&args);
        assert_eq!(mode_matches("check", mode), check, "{args:?}");
        assert_eq!(mode_matches("build", mode), build, "{args:?}");
        assert!(mode_matches("test", mode) && mode_matches("doctest", mode), "{args:?}");
    }
}

fn write_extern_fixture(root: &Path) -> PathBuf {
    let manifest = root.join("Cargo.toml");
    fs::create_dir(root.join("src")).unwrap();
    fs::create_dir_all(root.join("helper").join("src")).unwrap();
    fs::write(
        &manifest,
        "[workspace]\n[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\nhelper = { path = \"helper\" }\n",
    )
    .unwrap();
    fs::write(
        root.join("helper").join("Cargo.toml"),
        "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(root.join("helper").join("src").join("lib.rs"), "pub fn example() {}\n").unwrap();
    fs::write(root.join("src").join("lib.rs"), "pub fn example() { helper::example(); }\n").unwrap();
    manifest
}

fn capture_fixture_compilation(command: &mut Command, root: &Path) -> (Invocation, Vec<Artifact>) {
    let wrapper_source = root.join("wrapper.rs");
    let wrapper = root.join(format!("wrapper{}", std::env::consts::EXE_SUFFIX));
    fs::write(
        &wrapper_source,
        r#"use std::io::Write as _;

fn main() {
    let mut args = std::env::args().skip(1);
    let rustc = args.next().unwrap();
    let args: Vec<_> = args.collect();
    let output = std::process::Command::new(rustc).args(&args).output().unwrap();
    if args.windows(2).any(|pair| pair == ["--crate-name", "app"]) {
        std::fs::write("fixture-argv", args.join("\0")).unwrap();
        std::fs::write("fixture-diagnostics", &output.stderr).unwrap();
    }
    std::io::stdout().write_all(&output.stdout).unwrap();
    std::io::stderr().write_all(&output.stderr).unwrap();
    std::process::exit(output.status.code().unwrap_or(1));
}"#,
    )
    .unwrap();
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    run(Command::new(rustc).arg(wrapper_source).arg("-o").arg(&wrapper), "fixture wrapper").unwrap();
    let cargo_output = run(command.env("RUSTC_WRAPPER", wrapper), "fixture rustc with repeated externs").unwrap();
    let diagnostics = attest::diagnostic_stream(&fs::read(root.join("fixture-diagnostics")).unwrap()).unwrap();
    let capture = Invocation {
        args: fs::read_to_string(root.join("fixture-argv"))
            .unwrap()
            .split('\0')
            .map(str::to_owned)
            .collect(),
        cwd: root.to_owned(),
        manifest_dir: root.to_owned(),
        outputs: diagnostics.artifacts,
        unused: diagnostics.unused,
        dep_info: None,
    };
    (capture, artifacts(&cargo_output).unwrap())
}

fn assert_missing_artifact_is_rejected(capture: &Invocation) {
    let missing = artifacts(b"{not an artifact}\n").unwrap();
    let index = index_artifacts(&missing).unwrap();
    let error = bind_output(capture, &index).err().unwrap();
    assert!(
        error
            .to_string()
            .contains("cannot bind distinct compiler output to a Cargo artifact")
    );
}

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot copy, read, and remove real executable files")]
fn executable_copy_binding_requires_a_single_cargo_artifact_identity() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let output = |name| root.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    let copy = output("compiler-output");
    let first = output("first");
    let second = output("second");
    fs::copy(std::env::current_exe().unwrap(), &copy).unwrap();
    fs::copy(&copy, &first).unwrap();
    fs::copy(&copy, &second).unwrap();
    let capture: Invocation = serde_json::from_value(serde_json::json!({
        "manifest_dir": root, "cwd": root, "args": [], "outputs": [copy, first], "unused": [], "dep_info": null
    }))
    .unwrap();
    let artifact = |name, filenames: &[&PathBuf]| {
        serde_json::json!({
            "reason": "compiler-artifact", "package_id": name, "manifest_path": root.join("Cargo.toml"),
            "target": {"kind": ["bin"], "name": name, "src_path": root.join("main.rs"), "test": false},
            "profile": {"test": false}, "features": [], "filenames": filenames, "fresh": false
        })
    };
    let together = artifacts(artifact("fixture", &[&first, &second]).to_string().as_bytes()).unwrap();
    let index = index_artifacts(&together).unwrap();
    assert!(std::ptr::eq(
        std::ptr::from_ref(bind_output(&capture, &index).unwrap()),
        std::ptr::from_ref(&together[0])
    ));
    let split = format!("{}\n{}\n", artifact("fixture", &[&first]), artifact("other", &[&second]));
    let separate = artifacts(split.as_bytes()).unwrap();
    let index = index_artifacts(&separate).unwrap();
    let error = bind_output(&capture, &index).err().unwrap();
    assert!(error.to_string().contains("cannot bind distinct compiler output"), "{error}");
    fs::remove_file(second).unwrap();
    let error = bind_output(&capture, &index).err().unwrap();
    assert!(error.to_string().contains("cannot read Cargo executable"), "{error}");
}

#[test]
#[cfg_attr(miri, ignore = "builds a Cargo fixture and observes the real compiler invocation")]
fn repeated_externs_bind_only_to_one_cargo_artifact_record() {
    let fixture = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let root = fixture.path();
    let manifest = write_extern_fixture(root);
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let command = |subcommand| {
        let mut command = Command::new(&cargo);
        command
            .current_dir(root)
            .args([subcommand, "--lib", "--offline"])
            .arg("--target-dir")
            .arg(root.join("target"))
            .env_remove("CARGO_BUILD_TARGET")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER");
        command
    };
    let metadata = cargo_metadata::MetadataCommand::new().manifest_path(&manifest).exec().unwrap();
    let packages = Packages::new(&metadata, false).unwrap();
    let owner = &packages.ids[&metadata.root_package().unwrap().id.repr];
    let selected = BTreeSet::from([owner.clone()]);
    let mut graph = unit_graph(command("build").env("RUSTC_BOOTSTRAP", "1")).unwrap();
    assert_invalid_plain_graphs(&mut graph, &packages, &selected);
    let plan = Plan::parse(graph, &packages, &selected, Phase::Plain).unwrap();
    let [job] = plan.jobs.as_slice() else {
        panic!("expected one planned fixture job");
    };

    let messages = run(command("build").arg("--message-format=json"), "fixture build").unwrap();
    let initial_artifacts = artifacts(&messages).unwrap();
    let producer = initial_artifacts.iter().find(|artifact| artifact.target.name == "helper").unwrap();
    let output = |extension| {
        producer
            .filenames
            .iter()
            .find(|path| path.extension().is_some_and(|ext| ext == extension))
            .unwrap_or_else(|| panic!("Cargo did not report helper {extension}: {:?}", producer.filenames))
    };
    let rlib = output("rlib");
    let rmeta = output("rmeta");
    let extern_arg = |path: &Path| format!("--extern=helper={}", path.display());

    let (observation, compiled) = capture_fixture_compilation(
        command("rustc")
            .arg("--message-format=json")
            .args(["--", &extern_arg(rlib), &extern_arg(rmeta)]),
        root,
    );
    assert_missing_artifact_is_rejected(&observation);
    let raw_externs = attest::values(&observation.args, "--extern").unwrap();
    for path in [rlib, rmeta] {
        assert!(
            raw_externs.contains(&format!("helper={}", path.display()).as_str()),
            "{raw_externs:?}"
        );
    }
    let by_output = index_artifacts(&compiled).unwrap();
    let consumer = bind_output(&observation, &by_output).unwrap();
    let index = CompilerArtifacts {
        by_output,
        modes: BTreeMap::from([(std::ptr::from_ref(consumer), attest::emit_mode(&observation.args))]),
    };
    verify_compiler_input(&observation, consumer).unwrap();
    let app = Applicability {
        declarations: &[],
        resolve: &[],
        native: NATIVE,
        cfg: &[],
        platforms: None,
    };
    assert!(job_matches(job, consumer, &observation, &packages, &index, &app).unwrap());
    assert_extern_artifact_binding(job, root, &packages, &index, &messages, [rlib, rmeta]);

    #[cfg(any(unix, windows))]
    {
        let captures = root.join("captures");
        fs::create_dir(&captures).unwrap();
        #[cfg(unix)]
        let filename = {
            use std::os::unix::ffi::OsStringExt as _;
            OsString::from_vec(b"rustc-\xff".to_vec())
        };
        #[cfg(windows)]
        let filename = {
            use std::os::windows::ffi::OsStringExt as _;
            OsString::from_wide(&[u16::from(b'r'), 0xd800])
        };
        fs::write(captures.join(filename), serde_json::to_vec(&observation).unwrap()).unwrap();
        let (records, index) = compiler_records(&compiled, &captures, &packages, None).unwrap();
        let error = bind(plan, records, &index, &packages, &app, &selected, Phase::Plain).err().unwrap();
        assert!(error.to_string().contains("invalid compiler invocation token"), "{error}");
    }
}

fn assert_invalid_plain_graphs(graph: &mut Graph, packages: &Packages<'_>, selected: &BTreeSet<String>) {
    let empty = Graph {
        version: graph.version,
        units: Vec::new(),
        roots: Vec::new(),
    };
    let error = Plan::parse(empty, packages, selected, Phase::Plain).err().unwrap();
    assert!(error.to_string().contains("missing eligible production target"), "{error}");
    let roots = std::mem::replace(&mut graph.roots, vec![graph.units.len()]);
    let error = plain_roots(graph, packages, selected, &BTreeMap::new()).unwrap_err();
    assert!(error.to_string().contains("unknown Cargo plain unit index"), "{error}");
    graph.roots.clear();
    let error = plain_roots(graph, packages, selected, &BTreeMap::new()).unwrap_err();
    assert!(error.to_string().contains("orphan units"), "{error}");
    graph.roots = roots;
}

fn assert_extern_artifact_binding(
    job: &Job,
    root: &Path,
    packages: &Packages,
    index: &CompilerArtifacts<'_>,
    messages: &[u8],
    [rlib, rmeta]: [&PathBuf; 2],
) {
    let extern_arg = |path: &Path| format!("--extern=helper={}", path.display());
    let single = [extern_arg(rlib)];
    let repeat = [extern_arg(rlib), extern_arg(rlib)];
    assert_eq!(attest::externs(&single).unwrap(), attest::externs(&repeat).unwrap());
    let reversed = [extern_arg(rmeta), extern_arg(rlib)];
    for args in [&single[..], &repeat, &reversed] {
        assert!(extern_matches(job, args, root, packages, index).unwrap());
    }
    assert!(!extern_matches(job, &["--extern=helper".into()], root, packages, index).unwrap());
    let forced = [extern_arg(rlib), "--extern=force:helper".into()];
    assert!(!extern_matches(job, &forced, root, packages, index).unwrap());
    let unindexed = root.join("unindexed.rmeta");
    fs::copy(rmeta, &unindexed).unwrap();
    let missing = [extern_arg(rlib), extern_arg(&unindexed)];
    assert!(!extern_matches(job, &missing, root, packages, index).unwrap());

    let mut split_artifacts = artifacts(messages).unwrap();
    let mut other = artifacts(messages)
        .unwrap()
        .into_iter()
        .find(|artifact| artifact.target.name == "helper")
        .unwrap();
    let producer = split_artifacts
        .iter_mut()
        .find(|artifact| artifact.target.name == "helper")
        .unwrap();
    producer.filenames.retain(|path| path != rmeta);
    other.filenames.retain(|path| path == rmeta);
    split_artifacts.push(other);
    let split = CompilerArtifacts {
        by_output: index_artifacts(&split_artifacts).unwrap(),
        modes: BTreeMap::new(),
    };
    for path in [rlib, rmeta] {
        assert!(extern_matches(job, &[extern_arg(path)], root, packages, &split).unwrap());
    }
    assert!(!extern_matches(job, &reversed, root, packages, &split).unwrap());
}

fn published_plan_fixture() -> (Plan, CheckEvidence) {
    let job = |kind: &str, source: &str| Job {
        consumer: Variant {
            target: Target {
                package: "app".into(),
                kind: vec![kind.into()],
                name: "app".into(),
                source: source.into(),
            },
            mode: "check".into(),
            features: BTreeSet::new(),
            profile: String::new(),
            plan_profile: String::new(),
            platform: None,
        },
        edges: Vec::new(),
    };
    let bin = job("bin", "src/main.rs");
    let lib = job("lib", "src/lib.rs");
    let expected = || {
        vec![
            Bucket {
                job: bin.clone(),
                count: 1,
            },
            Bucket {
                job: lib.clone(),
                count: 1,
            },
        ]
    };
    let harnesses = || {
        vec![Harnesses {
            target: lib.consumer.target.clone(),
            count: 1,
        }]
    };
    let observation = |id: &str, job: &Job, test_harness| Observation {
        id: id.into(),
        phase: Phase::AllTargets,
        job: job.clone(),
        test_harness,
        test_compilation: test_harness,
        lint_unused: BTreeSet::new(),
        slots: Vec::new(),
    };
    let plan = Plan {
        jobs: vec![bin.clone(), lib.clone()],
        expected: expected(),
        harnesses: harnesses(),
        harness_jobs: BTreeMap::from([(lib.consumer.target.clone(), BTreeSet::from([lib.clone()]))]),
        plain_roots: BTreeSet::new(),
        empty_plain: false,
    };
    let check = CheckEvidence {
        phase: Phase::AllTargets,
        expected: expected(),
        harnesses: harnesses(),
        observed: vec![observation("0", &bin, false), observation("1", &lib, true)],
    };
    (plan, check)
}

#[test]
fn published_observation_rejects_contradictory_roles_and_noncanonical_sets() {
    let (_, check) = published_plan_fixture();
    let wire = serde_json::to_value(&check.observed[0]).unwrap();
    let app = Applicability {
        declarations: &[],
        resolve: &[],
        native: NATIVE,
        cfg: &[],
        platforms: None,
    };
    for (kind, phase, harness, compilation, expected) in [
        ("bin", "all-targets", true, false, "is not a test compilation"),
        ("custom-build", "all-targets", false, true, "is not a test consumer"),
        ("example", "plain", false, false, "reported in plain phase"),
    ] {
        let mut record = wire.clone();
        record["job"]["consumer"]["target"]["kind"] = serde_json::json!([kind]);
        record["phase"] = phase.into();
        record["test_harness"] = harness.into();
        record["test_compilation"] = compilation.into();
        let decoded = serde_json::from_value(record).unwrap();
        let error = app.validate(&decoded).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
    for names in [["z", "a"], ["a", "a"]] {
        let mut record = wire.clone();
        record["lint_unused"] = serde_json::json!(names);
        let error = serde_json::from_value::<Observation>(record).unwrap_err();
        assert!(error.to_string().contains("expected a strictly ordered set"), "{names:?}: {error}");
    }
}

#[test]
fn independent_plan_rejects_self_consistent_target_omission() {
    let (plan, mut check) = published_plan_fixture();
    let app = Applicability {
        declarations: &[],
        resolve: &[],
        native: NATIVE,
        cfg: &[],
        platforms: None,
    };
    check.validate(&app, false).unwrap();
    plan.verify_published(&check, NATIVE).unwrap();

    assert_eq!(check.expected.remove(0).job.consumer.target.kind, ["bin"]);
    assert!(!check.observed.remove(0).test_harness);
    check.observed[0].id = "0".into();
    check.validate(&app, false).unwrap();

    let error = plan.verify_published(&check, NATIVE).unwrap_err();
    assert!(
        error.to_string().contains(&format!(
            "published AllTargets plan differs from independent Cargo target/job coverage for {NATIVE}"
        )),
        "{error}"
    );
}

#[test]
fn each_plain_root_requires_a_matching_ordinary_consumer() {
    let (mut plan, mut check) = published_plan_fixture();
    plan.plain_roots = plan.jobs.iter().cloned().collect();
    plan.harness_jobs.clear();
    check.phase = Phase::Plain;
    for observation in &mut check.observed {
        observation.phase = Phase::Plain;
        observation.test_compilation = false;
        observation.test_harness = false;
    }
    plan.verify_observations(&check.observed).unwrap();

    let mut library = check.observed.pop().unwrap();
    let error = plan.verify_observations(&check.observed).unwrap_err();
    assert!(error.to_string().contains("requested production target app"), "{error}");
    library.test_compilation = true;
    check.observed.push(library);
    let error = plan.verify_observations(&check.observed).unwrap_err();
    assert!(error.to_string().contains("requested production target"), "{error}");
}

#[test]
fn panic_only_narrows_to_observable_complete_jobs() {
    let (plan, _) = published_plan_fixture();
    let mut abort = plan.jobs[1].clone();
    abort.consumer.plan_profile = r#"{"panic":"abort"}"#.into();
    let mut unwind = abort.clone();
    unwind.consumer.plan_profile = r#"{"panic":"unwind"}"#.into();
    let mut other_unwind = unwind.clone();
    other_unwind.consumer.plan_profile = r#"{"panic":"unwind","lto":"thin"}"#.into();
    let mut unknown = unwind.clone();
    unknown.consumer.plan_profile = r#"{"panic":"immediate-abort"}"#.into();
    let cfg = |value: &str| format!("panic=\"{value}\"").parse::<cargo_platform::Cfg>().unwrap();
    let unwind_cfg = [cfg("unwind")];
    let app = Applicability {
        declarations: &[],
        resolve: &[],
        native: NATIVE,
        cfg: &unwind_cfg,
        platforms: None,
    };

    for (cfg, expected) in [
        (&[][..], BTreeSet::from([&abort, &unwind])),
        (&[cfg("abort")], BTreeSet::from([&abort, &unwind])),
        (&[cfg("unwind"), cfg("abort")], BTreeSet::from([&abort, &unwind])),
        (&[cfg("unwind"), cfg("unwind")], BTreeSet::from([&abort, &unwind])),
        (&unwind_cfg, BTreeSet::from([&unwind])),
    ] {
        let mut choices = BTreeSet::from([&abort, &unwind]);
        narrow_panic_matches(&mut choices, &[], &Applicability { cfg, ..app }).unwrap();
        assert_eq!(choices, expected, "{cfg:?}");
    }

    for (input, args, expected) in [
        (BTreeSet::from([&abort, &unwind]), vec!["-Cpanic=abort"], BTreeSet::from([&abort])),
        (
            BTreeSet::from([&abort, &unwind]),
            vec!["-Cpanic=abort", "-Cpanic=unwind"],
            BTreeSet::from([&abort, &unwind]),
        ),
        (
            BTreeSet::from([&abort, &unwind, &other_unwind]),
            vec!["-Cpanic=unwind"],
            BTreeSet::from([&unwind, &other_unwind]),
        ),
        (
            BTreeSet::from([&abort, &unwind, &unknown]),
            vec!["-Cpanic=abort"],
            BTreeSet::from([&abort, &unwind, &unknown]),
        ),
        (BTreeSet::from([&abort]), vec!["-Cpanic=unwind"], BTreeSet::from([&abort])),
    ] {
        let mut choices = input;
        let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
        narrow_panic_matches(&mut choices, &args, &app).unwrap();
        assert_eq!(choices, expected, "{args:?}");
    }

    let platforms = BTreeMap::from([(
        None,
        PlatformContext {
            tuple: NATIVE.into(),
            cfg: vec![cfg("abort")],
        },
    )]);
    let mut choices = BTreeSet::from([&abort, &unwind]);
    narrow_panic_matches(
        &mut choices,
        &[],
        &Applicability {
            platforms: Some(&platforms),
            ..app
        },
    )
    .unwrap();
    assert_eq!(choices, BTreeSet::from([&abort, &unwind]));
}

#[test]
fn ambiguous_harness_needs_one_exact_test_or_bench_root() {
    let (plan, _) = published_plan_fixture();
    let mut abort = plan.jobs[1].clone();
    abort.consumer.plan_profile = r#"{"panic":"abort"}"#.into();
    let mut unwind = abort.clone();
    unwind.consumer.plan_profile = r#"{"panic":"unwind"}"#.into();
    let mut different_unwind = unwind.clone();
    different_unwind.consumer.plan_profile = r#"{"panic":"unwind","lto":"thin"}"#.into();
    let target = &abort.consumer.target;
    let app = Applicability {
        declarations: &[],
        resolve: &[],
        native: NATIVE,
        cfg: &[],
        platforms: None,
    };
    let plan_with_harnesses = |jobs| {
        let (mut plan, _) = published_plan_fixture();
        plan.harness_jobs.insert(target.clone(), jobs);
        plan
    };
    let choices = BTreeSet::from([abort.clone(), unwind.clone()]);
    let mut plan = plan_with_harnesses(choices.clone());
    plan.refine_harness_jobs(&app, || Ok(plan_with_harnesses(BTreeSet::from([abort.clone()]))))
        .unwrap();
    assert_eq!(plan.harness_jobs[target], BTreeSet::from([abort.clone()]));
    assert_eq!(plan.harnesses[0].count, 1);

    for roots in [choices.clone(), BTreeSet::from([different_unwind.clone()])] {
        let error = plan_with_harnesses(choices.clone())
            .refine_harness_jobs(&app, || Ok(plan_with_harnesses(roots.clone())))
            .unwrap_err();
        assert!(error.to_string().contains("unambiguous Cargo job bucket"), "{error}");
    }
    let error = plan_with_harnesses(BTreeSet::from([unwind, different_unwind]))
        .refine_harness_jobs(&app, || panic!("unrelated ambiguity must not query a second graph"))
        .unwrap_err();
    assert!(error.to_string().contains("unambiguous Cargo job bucket"), "{error}");
}

#[test]
fn independent_plan_rejects_changed_harness_declaration() {
    let (plan, mut check) = published_plan_fixture();
    plan.verify_published(&check, NATIVE).unwrap();

    check.harnesses[0].count = 2;
    let error = plan.verify_published(&check, NATIVE).unwrap_err();
    assert!(
        error.to_string().contains(&format!(
            "published AllTargets plan differs from independent Cargo target/job coverage for {NATIVE}"
        )),
        "{error}"
    );
}

#[test]
#[cfg_attr(miri, ignore = "queries Cargo metadata, compiler target capabilities, and unit graphs")]
fn foreign_plan_pins_leg_target_capability_and_checks_complete_build_profile() {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let version = run(Command::new(&cargo).arg("--version"), "Cargo version").unwrap();
    if !String::from_utf8(version).unwrap().contains("-nightly") {
        eprintln!("skipping foreign profile fixture: strict recipe requires nightly Cargo");
        return;
    }
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let root = dir.path();
    let manifest = root.join("Cargo.toml");
    fs::create_dir(root.join("src")).unwrap();
    fs::create_dir_all(root.join("helper/src")).unwrap();
    fs::write(
        &manifest,
        "[workspace]\n[package]\nname = \"profile-probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\nhelper = { path = \"helper\" }\n\
             [profile.dev.build-override]\ndebug = 2\nsplit-debuginfo = \"unpacked\"\n\
             [profile.dev.package.helper]\nsplit-debuginfo = \"packed\"\n\
             [profile.test.build-override]\ndebug = 2\nsplit-debuginfo = \"unpacked\"\n",
    )
    .unwrap();
    fs::write(
        root.join("helper/Cargo.toml"),
        "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(root.join("helper/src/lib.rs"), "pub fn example() {}\n").unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn example() { helper::example(); }\n").unwrap();
    fs::write(root.join("build.rs"), "fn main() {}\n").unwrap();
    let metadata = cargo_metadata::MetadataCommand::new().manifest_path(&manifest).exec().unwrap();
    let packages = Packages::new(&metadata, true).unwrap();
    let package = &packages.ids[&metadata.root_package().unwrap().id.repr];
    let selected = BTreeSet::from([package.clone()]);
    // Simulate an MSVC verifier of an Apple leg using a planning-only cross-target graph.
    let host = Applicability {
        declarations: &[],
        resolve: &[],
        native: NATIVE,
        cfg: &[],
        platforms: None,
    };
    let leg = Applicability {
        native: "x86_64-apple-darwin",
        ..host
    };
    let recipe = Recipe {
        manifest: &manifest,
        selectors: &[],
        locked: true,
        split_debuginfo: None,
    };
    let host_recipe = recipe.for_strict_target(host.native).unwrap();
    assert_eq!(host_recipe.split_debuginfo, Some("packed"));
    let recipe = recipe.for_strict_target(leg.native).unwrap();
    let mut graph = unit_graph(recipe.command(Phase::Plain).args(["--target", leg.native])).unwrap();
    let helper = graph.units.iter().find(|unit| unit.target.name == "helper").unwrap();
    assert_eq!(helper.profile["split_debuginfo"], "packed");
    project_native(&mut graph, &packages, &host, &leg).unwrap();
    let plan = Plan::parse(graph, &packages, &selected, Phase::Plain).unwrap();
    let mut check = CheckEvidence {
        phase: Phase::Plain,
        expected: plan.expected,
        harnesses: plan.harnesses,
        observed: vec![],
    };
    let error = recipe.verify(Phase::Plain, &check, &packages, &selected, &host, &leg).unwrap_err();
    assert!(error.to_string().contains("compiler jobs do not cover"), "{error}");
    let build = check
        .expected
        .iter_mut()
        .find(|bucket| bucket.job.consumer.mode == "build" && bucket.job.consumer.target.kind == ["custom-build"])
        .unwrap();
    let mut profile: Value = serde_json::from_str(&build.job.consumer.plan_profile).unwrap();
    assert_eq!(profile["debuginfo"], 2);
    assert_eq!(profile["split_debuginfo"], "off");
    profile["split_debuginfo"] = host_recipe.split_debuginfo.unwrap().into();
    build.job.consumer.plan_profile = serde_json::to_string(&profile).unwrap();
    let error = recipe.verify(Phase::Plain, &check, &packages, &selected, &host, &leg).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("plan differs from independent Cargo target/job coverage")
    );

    let mut command = Command::new(cargo);
    command.args([
        "test",
        "--doc",
        "--all-features",
        "--locked",
        "--target",
        leg.native,
        "--manifest-path",
    ]);
    command.arg(&manifest);
    recipe.pin_profile(&mut command);
    let mut graph = unit_graph(&mut command).unwrap();
    project_native(&mut graph, &packages, &host, &leg).unwrap();
    let docs = project_doctest(graph, &packages, package).unwrap();
    let profile: Value = serde_json::from_str(&docs.consumer.plan_profile).unwrap();
    assert_eq!(profile["split_debuginfo"], "off");
    recipe.verify_doctest(&docs, &packages, &host, &leg).unwrap();
}

#[test]
#[cfg_attr(miri, ignore = "queries Cargo metadata and unit graphs through subprocesses")]
fn foreign_plans_ignore_normal_dependencies_only_for_build_script_host_units() {
    let fixture = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let root = fixture.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("helper").join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [workspace]\nmembers = [\"helper\"]\nresolver = \"2\"\n\
             [target.'cfg(windows)'.dependencies]\nhelper = { path = \"helper\" }\n",
    )
    .unwrap();
    fs::write(root.join("src").join("lib.rs"), "").unwrap();
    fs::write(root.join("build.rs"), "fn main() {}\n").unwrap();
    fs::write(root.join("helper").join("src").join("lib.rs"), "").unwrap();
    fs::write(
        root.join("helper").join("Cargo.toml"),
        "[package]\nname = \"helper\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let metadata = cargo_metadata::MetadataCommand::new()
        .manifest_path(root.join("Cargo.toml"))
        .exec()
        .unwrap();
    let packages = Packages::new(&metadata, true).unwrap();
    let host = Applicability {
        declarations: &[],
        resolve: &[],
        native: "aarch64-pc-windows-msvc",
        cfg: &["windows".parse().unwrap()],
        platforms: None,
    };
    let leg = Applicability {
        declarations: &[],
        resolve: &[],
        native: "x86_64-unknown-linux-gnu",
        cfg: &["unix".parse().unwrap()],
        platforms: None,
    };
    let mut command = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    command
        .env("RUSTC_BOOTSTRAP", "1")
        .args(["check", "--target", leg.native, "--manifest-path"]);
    command.arg(root.join("Cargo.toml"));
    let mut graph = unit_graph(&mut command).unwrap();
    project_native(&mut graph, &packages, &host, &leg).unwrap();

    let manifest = root.join("Cargo.toml");
    let contents = fs::read_to_string(&manifest).unwrap();
    fs::write(&manifest, format!("{contents}\n[lib]\nproc-macro = true\n")).unwrap();
    let metadata = cargo_metadata::MetadataCommand::new().manifest_path(&manifest).exec().unwrap();
    let packages = Packages::new(&metadata, true).unwrap();
    let mut command = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    command
        .env("RUSTC_BOOTSTRAP", "1")
        .args(["check", "--target", leg.native, "--manifest-path"])
        .arg(&manifest);
    let mut graph = unit_graph(&mut command).unwrap();
    let error = project_native(&mut graph, &packages, &host, &leg).unwrap_err();
    assert!(error.to_string().contains("platform-dependent edge helper"), "{error}");
}

fn all_targets_observations() -> [Observation; 2] {
    let variant = |package: &str| Variant {
        target: Target {
            package: package.into(),
            kind: vec!["lib".into()],
            name: package.into(),
            source: "src/lib.rs".into(),
        },
        mode: "check".into(),
        platform: None,
        profile: String::new(),
        plan_profile: String::new(),
        features: BTreeSet::new(),
    };
    let edge = Edge {
        alias: "dep".into(),
        producer: variant("dep"),
        public: false,
        no_prelude: false,
        no_unused: false,
    };
    let job = Job {
        consumer: variant("root"),
        edges: vec![edge.clone()],
    };
    let observation = |id: &str, test_harness| Observation {
        id: id.into(),
        phase: Phase::AllTargets,
        job: job.clone(),
        test_harness,
        test_compilation: test_harness,
        lint_unused: BTreeSet::new(),
        slots: vec![Slot {
            edge: edge.clone(),
            members: vec![0],
            unused: false,
        }],
    };
    [observation("0", false), observation("1", true)]
}

#[test]
fn a_valid_positive_does_not_cover_incomplete_or_replayed_jobs() {
    let declaration = Declaration {
        manifest: "Cargo.toml".into(),
        owner: "root".into(),
        name: "dep".into(),
        package: "dep".into(),
        target: None,
        kind: Kind::Normal,
        optional: false,
        default_features: true,
        activators: BTreeSet::new(),
        features: BTreeSet::new(),
        requirement: "*".into(),
        exclusion: None,
    };
    let app = Applicability {
        declarations: &[declaration],
        resolve: &[Resolution {
            declaration: 0,
            producer: "dep".into(),
            alias: "dep".into(),
        }],
        native: "aarch64-pc-windows-msvc",
        cfg: &[],
        platforms: None,
    };
    let [positive, harness] = all_targets_observations();
    let job = &positive.job;
    let evidence = |observed| CheckEvidence {
        phase: Phase::AllTargets,
        expected: vec![Bucket {
            job: job.clone(),
            count: 2,
        }],
        harnesses: vec![Harnesses {
            target: job.consumer.target.clone(),
            count: 1,
        }],
        observed,
    };
    evidence(vec![positive.clone(), harness.clone()]).validate(&app, false).unwrap();
    let error = evidence(vec![positive.clone()]).validate(&app, false).unwrap_err();
    assert!(error.to_string().contains("compiler jobs do not cover"), "{error}");
    for (damaged, expected) in [
        (
            Observation {
                id: "0".into(),
                ..harness.clone()
            },
            "duplicate or wrong-phase compiler job",
        ),
        (
            Observation {
                test_harness: false,
                ..harness.clone()
            },
            "actual harnesses do not match requested target coverage",
        ),
        (
            Observation {
                phase: Phase::Plain,
                ..harness.clone()
            },
            "duplicate or wrong-phase compiler job",
        ),
        (
            Observation {
                slots: Vec::new(),
                ..harness.clone()
            },
            "extern slots or declaration membership",
        ),
        (
            Observation {
                lint_unused: BTreeSet::from(["unrelated".into()]),
                ..harness.clone()
            },
            "unused extern diagnostics do not match",
        ),
        (
            Observation {
                test_compilation: false,
                ..harness
            },
            "is not a test compilation",
        ),
    ] {
        let error = evidence(vec![positive.clone(), damaged]).validate(&app, false).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
}
