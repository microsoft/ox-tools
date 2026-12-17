// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;
use crate::edges::{Declaration, Kind, Resolution};

const NATIVE: &str = "aarch64-pc-windows-msvc";

#[test]
fn source_identities_drop_url_user_information() {
    assert_eq!(
        portable_source("git+ssh://git@github.com/org/repo.git?branch=main#abc"),
        "git+ssh://github.com/org/repo.git?branch=main#abc"
    );
    assert_eq!(portable_source("git+https://user:token@host/repo"), "git+https://host/repo");
    assert_eq!(
        portable_source("registry+https://github.com/rust-lang/crates.io-index"),
        "registry+https://github.com/rust-lang/crates.io-index"
    );
    assert_eq!(portable_source("git+https://host/a@b"), "git+https://host/a@b");
    assert_eq!(portable_source("opaque"), "opaque");
}

#[test]
fn target_options_read_inline_and_array_of_tables_declarations() {
    let target = Target {
        package: "fixture".into(),
        kind: vec!["test".into()],
        name: "b".into(),
        source: "tests/b.rs".into(),
    };
    for manifest in [
        "[[test]]\nname = \"a\"\n[[test]]\nname = \"b\"\nharness = false\n",
        "test = [{ name = \"a\" }, { name = \"b\", harness = false }]\n",
        "test = [{ path = \"tests/b.rs\", harness = false }]\n",
    ] {
        let document = manifest.parse::<toml_edit::DocumentMut>().unwrap();
        assert_eq!(target_option(&document, &target, "harness"), Some(false), "{manifest}");
    }
    let document = "test = [{ name = \"a\", harness = false }]\n"
        .parse::<toml_edit::DocumentMut>()
        .unwrap();
    assert_eq!(target_option(&document, &target, "harness"), None);
}

#[test]
fn check_build_directories_are_isolated_by_phase() {
    let root = Path::new(r#"evidence "quoted"\separator"#);
    let recipe = Recipe {
        manifest: Path::new("Cargo.toml"),
        selectors: &[],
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
        use std::os::unix::ffi::OsStrExt as _;

        let literal = root.join(r"src\lib.rs");
        assert!(portable_path(root, &literal).unwrap_err().to_string().contains("non-portable"));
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
        "manifest_dir": root, "cwd": root, "args": [], "outputs": [copy, first], "unused": []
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
    let fixture = tempfile::tempdir().unwrap();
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
    let packages = Packages::new(&metadata);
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
    let platforms = BTreeMap::from([(
        None,
        PlatformContext {
            tuple: NATIVE.into(),
            cfg: Vec::new(),
        },
    )]);
    let app = Applicability {
        declarations: &[],
        resolve: &[],
        platforms: Some(&platforms),
    };
    assert!(job_matches(job, consumer, &observation, &packages, &index, &app).unwrap());
    let error = job_matches(
        job,
        consumer,
        &observation,
        &packages,
        &index,
        &Applicability { platforms: None, ..app },
    )
    .unwrap_err();
    assert!(error.to_string().contains("missing Cargo compiler platforms"), "{error}");
    assert_extern_artifact_binding(job, root, &packages, &index, &messages, [rlib, rmeta]);
    #[cfg(any(unix, windows))]
    assert_non_unicode_capture_is_rejected(root, &observation, &compiled, plan, &packages, &app, &selected);
}

#[cfg(any(unix, windows))]
fn assert_non_unicode_capture_is_rejected(
    root: &Path,
    observation: &Invocation,
    compiled: &[Artifact],
    plan: Plan,
    packages: &Packages<'_>,
    app: &Applicability<'_>,
    selected: &BTreeSet<String>,
) {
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
    fs::write(captures.join(filename), serde_json::to_vec(observation).unwrap()).unwrap();
    let (records, index) = compiler_records(compiled, &captures).unwrap();
    let error = bind(plan, records, &index, packages, app, selected, Phase::Plain).err().unwrap();
    assert!(error.to_string().contains("invalid compiler invocation token"), "{error}");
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

fn plan_fixture() -> (Plan, CheckEvidence) {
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
fn observation_roles_reject_contradictory_phases_and_targets() {
    let (_, check) = plan_fixture();
    let app = Applicability {
        declarations: &[],
        resolve: &[],
        platforms: None,
    };
    for (kind, phase, harness, compilation, expected) in [
        ("bin", Phase::AllTargets, true, false, "is not a test compilation"),
        ("custom-build", Phase::AllTargets, false, true, "is not a test consumer"),
        ("example", Phase::Plain, false, false, "reported in plain phase"),
    ] {
        let mut record = check.observed[0].clone();
        record.job.consumer.target.kind = vec![kind.into()];
        record.phase = phase;
        record.test_harness = harness;
        record.test_compilation = compilation;
        let error = app.validate(&record).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
}

#[test]
fn each_plain_root_requires_a_matching_ordinary_consumer() {
    let (mut plan, mut check) = plan_fixture();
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
    let (plan, _) = plan_fixture();
    let mut abort = plan.jobs[1].clone();
    abort.consumer.plan_profile = r#"{"panic":"abort"}"#.into();
    let mut unwind = abort.clone();
    unwind.consumer.plan_profile = r#"{"panic":"unwind"}"#.into();
    let mut other_unwind = unwind.clone();
    other_unwind.consumer.plan_profile = r#"{"panic":"unwind","lto":"thin"}"#.into();
    let mut unknown = unwind.clone();
    unknown.consumer.plan_profile = r#"{"panic":"immediate-abort"}"#.into();
    let cfg = |value: &str| format!("panic=\"{value}\"").parse::<cargo_platform::Cfg>().unwrap();
    let platforms_with = |cfg: &[cargo_platform::Cfg]| {
        BTreeMap::from([(
            None,
            PlatformContext {
                tuple: NATIVE.into(),
                cfg: cfg.to_vec(),
            },
        )])
    };
    let unwind_platforms = platforms_with(&[cfg("unwind")]);
    let app = Applicability {
        declarations: &[],
        resolve: &[],
        platforms: Some(&unwind_platforms),
    };

    for (cfg, expected) in [
        (&[][..], BTreeSet::from([&abort, &unwind])),
        (&[cfg("abort")], BTreeSet::from([&abort, &unwind])),
        (&[cfg("unwind"), cfg("abort")], BTreeSet::from([&abort, &unwind])),
        (&[cfg("unwind"), cfg("unwind")], BTreeSet::from([&abort, &unwind])),
        (&[cfg("unwind")], BTreeSet::from([&unwind])),
    ] {
        let platforms = platforms_with(cfg);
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
        assert_eq!(choices, expected, "{cfg:?}");
    }
    let mut choices = BTreeSet::from([&abort, &unwind]);
    narrow_panic_matches(&mut choices, &[], &Applicability { platforms: None, ..app }).unwrap();
    assert_eq!(choices, BTreeSet::from([&abort, &unwind]));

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
