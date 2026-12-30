// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use serde_json::json;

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
        crate_types: vec!["bin".into()],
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
        executable: Path::new("checker"),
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
            executable: Path::new("checker"),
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
{"reason":"compiler-artifact","package_id":"fixture","manifest_path":"Cargo.toml","target":{"kind":["lib"],"crate_types":["lib"],"name":"fixture","src_path":"src/lib.rs","test":false},"profile":{"test":false},"features":[],"filenames":["libfixture.rmeta"],"fresh":false}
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
            "target": {"kind": ["bin"], "crate_types": ["bin"], "name": name, "src_path": root.join("main.rs"), "test": false},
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
    // Both outputs stay valid for the same producer; the split changes only which artifact record
    // holds each, so a repeated extern spanning the two records is rejected.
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
                crate_types: vec![kind.into()],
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
            crate_types: vec!["lib".into()],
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
        missing_lib: false,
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

#[test]
fn compile_profiles_keep_only_supported_codegen_fields() {
    assert_eq!(profile(&unit_profile()).unwrap(), r#"["0",2,true,true]"#);
    for value in [
        "0",
        "1",
        "2",
        "3",
        "s",
        "z",
        "none",
        "limited",
        "full",
        "line-tables-only",
        "line-directives-only",
    ] {
        let mut info = unit_profile();
        info["debuginfo"] = json!(value);
        assert_eq!(profile(&info).unwrap(), format!(r#"["0","{value}",true,true]"#));
    }
    for key in ["opt_level", "debuginfo", "debug_assertions", "overflow_checks"] {
        let mut info = unit_profile();
        info.as_object_mut().unwrap().remove(key);
        let error = profile(&info).unwrap_err();
        assert!(error.to_string().contains(&format!("missing {key}")), "{error}");
        for unsupported in [json!("4"), json!(null), json!([0])] {
            let mut info = unit_profile();
            info[key] = unsupported;
            let error = profile(&info).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("unsupported Cargo compile profile field {key}")),
                "{error}"
            );
        }
    }
}

#[test]
fn empty_plain_evidence_rejects_rows_and_doctests_never_validate_as_check_plans() {
    let app = Applicability {
        declarations: &[],
        resolve: &[],
        platforms: None,
    };
    plan_fixture().1.validate(&app, false).unwrap();
    let empty = || CheckEvidence {
        phase: Phase::Plain,
        expected: Vec::new(),
        harnesses: Vec::new(),
        observed: Vec::new(),
    };
    empty().validate(&app, true).unwrap();
    for evidence in [
        CheckEvidence {
            observed: plan_fixture().1.observed,
            ..empty()
        },
        CheckEvidence {
            harnesses: plan_fixture().1.harnesses,
            ..empty()
        },
        CheckEvidence {
            expected: plan_fixture().1.expected,
            ..empty()
        },
    ] {
        let error = evidence.validate(&app, true).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unexpected compiler observations or rows for empty Cargo plain plan"),
            "{error}"
        );
    }
    for (phase, empty_plain) in [(Phase::AllTargets, true), (Phase::AllTargets, false), (Phase::Plain, false)] {
        let error = CheckEvidence { phase, ..empty() }.validate(&app, empty_plain).unwrap_err();
        assert!(
            error.to_string().contains(&format!("missing or invalid check plan for {phase:?}")),
            "{error}"
        );
    }
    let doctests = CheckEvidence {
        phase: Phase::Doctests,
        ..plan_fixture().1
    };
    let error = doctests.validate(&app, false).unwrap_err();
    assert!(error.to_string().contains("missing or invalid check plan for Doctests"), "{error}");
    for mode in ["check", "build", "test", "doctest"] {
        let (_, mut check) = plan_fixture();
        for bucket in &mut check.expected {
            bucket.job.consumer.mode = mode.into();
        }
        for observation in &mut check.observed {
            observation.job.consumer.mode = mode.into();
        }
        let result = check.validate(&app, false);
        if mode == "doctest" {
            let error = result.unwrap_err();
            assert!(error.to_string().contains("duplicate or wrong-phase compiler job"), "{error}");
        } else {
            result.unwrap();
        }
    }
}

#[test]
fn platform_probe_logs_require_one_host_and_at_most_one_explicit_target() {
    let line = |probe: attest::PlatformProbe| serde_json::to_string(&probe).unwrap();
    let host = |tuple: &str| line(attest::PlatformProbe::Host(tuple.into()));
    let cfg = |target: Option<&str>| {
        line(attest::PlatformProbe::Cfg {
            target: target.map(str::to_owned),
            lines: vec!["unix".into()],
        })
    };
    let invalid_cfg = line(attest::PlatformProbe::Cfg {
        target: None,
        lines: vec!["not a cfg(".into()],
    });
    for (records, expected) in [
        (vec![host(NATIVE), "not json".into()], "malformed Cargo target-info record"),
        (vec![host(NATIVE), invalid_cfg], "unsupported rustc cfg"),
        (vec![host(NATIVE), host("other"), cfg(None)], "disagree on the host tuple"),
        (vec![cfg(None)], "missing Cargo compiler host identity probe"),
        (vec![host(NATIVE), cfg(Some(NATIVE))], "missing Cargo host cfg probe"),
        (
            vec![host(NATIVE), cfg(None), cfg(Some("first")), cfg(Some("second"))],
            "at most one explicit Cargo build target",
        ),
    ] {
        let error = read_platforms(&records.join("\n")).err().unwrap();
        assert!(error.to_string().contains(expected), "{expected}: {error}");
    }
    let platforms = read_platforms(&[host(NATIVE), host(NATIVE), cfg(None), cfg(Some("first"))].join("\n")).unwrap();
    assert_eq!(platform_context(&platforms, None).unwrap().tuple, NATIVE);
    assert_eq!(platform_context(&platforms, Some("first")).unwrap().tuple, "first");
}

#[test]
fn panic_narrowing_requires_the_candidates_platform_probe() {
    let (plan, _) = plan_fixture();
    let mut abort = plan.jobs[1].clone();
    abort.consumer.platform = Some("x86_64-unknown-linux-gnu".into());
    abort.consumer.plan_profile = r#"{"panic":"abort"}"#.into();
    let mut unwind = abort.clone();
    unwind.consumer.plan_profile = r#"{"panic":"unwind"}"#.into();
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
    let mut choices = BTreeSet::from([&abort, &unwind]);
    let error = narrow_panic_matches(&mut choices, &[], &app).unwrap_err();
    assert!(error.to_string().contains("missing Cargo compiler cfg probe"), "{error}");
}

type TargetSpec<'a> = (&'a str, &'a str, &'a str, &'a [&'a str]);
type UnitTarget<'a> = (&'a str, &'a str, &'a str);

const LIB: UnitTarget<'static> = ("lib", "app", "src/lib.rs");
const DEP: UnitTarget<'static> = ("lib", "dep", "src/lib.rs");
const LIB_SPEC: TargetSpec<'static> = ("lib", "app", "src/lib.rs", &[]);

fn unit_profile() -> Value {
    json!({
        "name": "dev", "opt_level": "0", "debuginfo": 2, "debug_assertions": true,
        "overflow_checks": true, "test": false, "panic": "unwind"
    })
}

fn write_file(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

/// The crate type Cargo reports for a target of this single kind.
fn crate_type(kind: &str) -> &str {
    if crate::edges::linkable(kind) || matches!(kind, "cdylib" | "staticlib") {
        kind
    } else {
        "bin"
    }
}

fn package_json(name: &str, base: &Path, targets: &[TargetSpec<'_>], features: &[&str]) -> Value {
    let targets: Vec<_> = targets
        .iter()
        .map(|&(kind, target, path, required)| {
            let src_path = base.join(path);
            write_file(&src_path, "");
            json!({
                "kind": [kind], "crate_types": [crate_type(kind)], "name": target,
                "src_path": src_path, "edition": "2021", "doc": true, "doctest": false, "test": true,
                "required-features": required
            })
        })
        .collect();
    let features: BTreeMap<_, Vec<String>> = features.iter().map(|feature| (*feature, Vec::new())).collect();
    json!({
        "name": name, "version": "0.1.0", "id": name, "license": null, "license_file": null, "description": null,
        "source": null, "dependencies": [], "targets": targets, "features": features,
        "manifest_path": base.join("Cargo.toml"), "metadata": {}, "publish": null, "authors": [], "categories": [],
        "keywords": [], "readme": null, "repository": null, "homepage": null, "documentation": null,
        "edition": "2021", "links": null, "default_run": null, "rust_version": null
    })
}

fn graph(units: &[Value], roots: &[usize]) -> Graph {
    serde_json::from_value(json!({"version": 1, "units": units, "roots": roots})).unwrap()
}

/// A resolved workspace with an `app` package at the root and a `dep` library under `dep/`.
struct Workspace {
    _dir: tempfile::TempDir,
    root: PathBuf,
    metadata: Metadata,
}

impl Workspace {
    fn new(manifest: &str, targets: &[TargetSpec<'_>], features: &[&str], dep_member: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let dep_root = root.join("dep");
        write_file(
            &root.join("Cargo.toml"),
            &format!("[package]\nname = \"app\"\nversion = \"0.1.0\"\n{manifest}"),
        );
        write_file(&dep_root.join("Cargo.toml"), "[package]\nname = \"dep\"\nversion = \"0.1.0\"\n");
        let dep = package_json("dep", &dep_root, &[("lib", "dep", "src/lib.rs", &[])], &[]);
        let app = package_json("app", &root, targets, features);
        let members = if dep_member { vec!["dep", "app"] } else { vec!["app"] };
        let metadata = serde_json::from_value(json!({
            "workspace_members": members, "workspace_default_members": [], "packages": [dep, app], "resolve": null,
            "target_directory": root.join("target"), "workspace_root": root, "version": 1, "metadata": {}
        }))
        .expect("the synthetic metadata follows Cargo's JSON format");
        Self { _dir: dir, root, metadata }
    }

    fn packages(&self) -> Packages<'_> {
        Packages::new(&self.metadata)
    }

    fn id(&self, package: &str) -> String {
        self.packages().ids[package].clone()
    }

    fn unit(&self, package: &str, (kind, name, path): UnitTarget<'_>, mode: &str, test: bool, deps: &[(usize, &str)]) -> Value {
        let base = if package == "dep" {
            self.root.join("dep")
        } else {
            self.root.clone()
        };
        let dependencies: Vec<_> = deps
            .iter()
            .map(|(index, name)| json!({"index": index, "extern_crate_name": name, "public": false, "noprelude": false, "nounused": false}))
            .collect();
        json!({
            "pkg_id": package, "target": {"kind": [kind], "crate_types": [crate_type(kind)], "name": name, "src_path": base.join(path), "test": test},
            "profile": unit_profile(), "platform": null, "mode": mode, "features": [], "dependencies": dependencies
        })
    }
}

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot canonicalize synthetic workspace files")]
fn plans_skip_unselected_units_build_script_runs_and_non_doctests() {
    let ws = Workspace::new("", &[LIB_SPEC, ("custom-build", "build-script-build", "build.rs", &[])], &[], false);
    let packages = ws.packages();
    let selected = BTreeSet::from([ws.id("app")]);
    let build = ("custom-build", "build-script-build", "build.rs");
    let units = [
        ws.unit("app", LIB, "check", false, &[(1, "build_script_build"), (3, "dep")]),
        ws.unit("app", build, "run-custom-build", false, &[(2, "build_script_build")]),
        ws.unit("app", build, "build", false, &[]),
        ws.unit("dep", DEP, "check", false, &[]),
    ];
    let plan = Plan::parse(graph(&units, &[0]), &packages, &selected, Phase::Plain).unwrap();
    let jobs: Vec<_> = plan
        .jobs
        .iter()
        .map(|job| (job.consumer.target.name.as_str(), job.consumer.mode.as_str()))
        .collect();
    assert_eq!(jobs, [("app", "check"), ("build-script-build", "build")]);
    let edges: Vec<_> = plan.jobs[0]
        .edges
        .iter()
        .map(|edge| (edge.alias.clone(), edge.producer.target.package.clone()))
        .collect();
    assert_eq!(edges, [("dep".to_owned(), ws.id("dep"))]);
    assert_eq!(plan.plain_roots, BTreeSet::from([plan.jobs[0].clone()]));
    assert_eq!(plan.expected.iter().map(|bucket| bucket.count).collect::<Vec<_>>(), [1, 1]);
    assert!(!plan.empty_plain);

    let doctests = |count: usize| {
        let mut units = vec![ws.unit("app", LIB, "check", false, &[])];
        units.extend((0..count).map(|_| ws.unit("app", LIB, "doctest", false, &[(0, "app")])));
        graph(&units, &(1..=count).collect::<Vec<_>>())
    };
    let job = project_doctest(doctests(1), &packages, &ws.id("app")).unwrap();
    assert_eq!(job.consumer.mode, "doctest");
    assert_eq!(job.edges.iter().map(|edge| edge.alias.as_str()).collect::<Vec<_>>(), ["app"]);
    let error = project_doctest(doctests(2), &packages, &ws.id("app")).unwrap_err();
    assert!(error.to_string().contains("exactly one doctest target"), "{error}");
    assert!(error.to_string().contains("got 2"), "{error}");
    let error = project_doctest(graph(&[], &[]), &packages, &ws.id("app")).unwrap_err();
    assert!(error.to_string().contains("missing or unsupported Cargo unit graph"), "{error}");

    let (job, platforms) = doctest_job((doctests(1), Platforms::new()), &packages, &ws.id("app")).unwrap();
    assert_eq!(job.consumer.mode, "doctest");
    assert!(platforms.is_empty());
    let Err(error) = doctest_job((doctests(2), Platforms::new()), &packages, &ws.id("app")) else {
        panic!("two doctest units are rejected");
    };
    assert!(error.to_string().contains("exactly one doctest target"), "{error}");
}

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot canonicalize synthetic workspace files")]
fn plans_expect_externs_only_for_linkable_producers() {
    // Cargo builds static and C dynamic libraries and binaries before their dependents but passes them no extern.
    let ws = Workspace::new("", &[LIB_SPEC], &[], false);
    let packages = ws.packages();
    let selected = BTreeSet::from([ws.id("app")]);
    let mut mixed = ws.unit("dep", ("cdylib", "dep", "src/lib.rs"), "build", false, &[]);
    mixed["target"]["kind"] = json!(["cdylib", "rlib"]);
    let units = [
        ws.unit("app", LIB, "check", false, &[(1, "st"), (2, "cd"), (3, "tool"), (4, "mixed")]),
        ws.unit("dep", ("staticlib", "dep", "src/lib.rs"), "build", false, &[]),
        ws.unit("dep", ("cdylib", "dep", "src/lib.rs"), "build", false, &[]),
        ws.unit("dep", ("bin", "dep", "src/lib.rs"), "build", false, &[]),
        mixed,
    ];
    let plan = Plan::parse(graph(&units, &[0]), &packages, &selected, Phase::Plain).unwrap();
    let edges: Vec<_> = plan.jobs[0].edges.iter().map(|edge| edge.alias.as_str()).collect();
    assert_eq!(edges, ["mixed"]);
}

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot canonicalize synthetic workspace files")]
fn plan_parsing_rejects_unsupported_graphs_modes_and_units() {
    let ws = Workspace::new("", &[LIB_SPEC], &[], false);
    let packages = ws.packages();
    let selected = BTreeSet::from([ws.id("app")]);
    let lib = || vec![ws.unit("app", LIB, "check", false, &[])];
    let mut future = graph(&lib(), &[0]);
    future.version = 2;
    for (input, phase, expected) in [
        (future, Phase::Plain, "missing or unsupported Cargo unit graph"),
        (graph(&[], &[]), Phase::AllTargets, "missing or unsupported Cargo unit graph"),
        (graph(&lib(), &[]), Phase::Plain, "missing or unsupported Cargo unit graph"),
        (graph(&[], &[0]), Phase::Plain, "unknown Cargo plain unit index"),
        (
            graph(&[ws.unit("app", LIB, "rustdoc", false, &[])], &[0]),
            Phase::Plain,
            "unsupported compiler mode rustdoc for app",
        ),
        (
            graph(&[ws.unit("app", LIB, "check", false, &[(1, "ghost")])], &[0]),
            Phase::Plain,
            "unknown Cargo producer unit",
        ),
        (graph(&lib(), &[1]), Phase::AllTargets, "unknown Cargo root unit"),
        (
            graph(&[ws.unit("app", LIB, "run-custom-build", true, &[])], &[0]),
            Phase::AllTargets,
            "no compiler job for requested target app",
        ),
        (
            graph(&[ws.unit("app", LIB, "test", false, &[])], &[0]),
            Phase::Plain,
            "unexpected Cargo plain root mode test",
        ),
    ] {
        let error = Plan::parse(input, &packages, &selected, phase).err().unwrap();
        assert!(error.to_string().contains(expected), "{expected}: {error}");
    }

    let tests_only = Workspace::new("", &[("test", "it", "tests/it.rs", &[])], &[], false);
    let selected = BTreeSet::from([tests_only.id("app")]);
    let plan = Plan::parse(graph(&[], &[]), &tests_only.packages(), &selected, Phase::Plain).unwrap();
    assert!(plan.empty_plain && plan.jobs.is_empty() && plan.expected.is_empty());
}

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot canonicalize synthetic workspace files")]
fn plain_roots_must_cover_every_eligible_selected_production_target() {
    let targets: [TargetSpec<'_>; 4] = [
        ("test", "it", "tests/it.rs", &[]),
        LIB_SPEC,
        ("bin", "tool", "src/bin/tool.rs", &["missing"]),
        ("bin", "cli", "src/main.rs", &["dep/feature"]),
    ];
    let units = |ws: &Workspace| {
        vec![
            ws.unit("app", LIB, "check", false, &[(1, "dep")]),
            ws.unit("dep", DEP, "check", false, &[]),
        ]
    };
    let parse = |ws: &Workspace, selected: &[&str], roots: &[usize]| {
        let selected = selected.iter().map(|package| ws.id(package)).collect();
        Plan::parse(graph(&units(ws), roots), &ws.packages(), &selected, Phase::Plain)
    };
    let ws = Workspace::new("", &targets, &["present"], true);
    let plan = parse(&ws, &["app"], &[0]).unwrap();
    let roots: Vec<_> = plan.plain_roots.iter().map(|job| job.consumer.target.name.as_str()).collect();
    assert_eq!(roots, ["app"]);

    let enabled = Workspace::new("", &targets, &["missing"], true);
    let ungated = Workspace::new("", &[LIB_SPEC, ("bin", "cli", "src/main.rs", &[])], &[], true);
    let foreign = Workspace::new("", &[LIB_SPEC], &[], false);
    for (ws, selected, roots, expected) in [
        (&ws, &["app"][..], &[0, 1][..], "unexpected Cargo plain root"),
        (&enabled, &["app"], &[0], "missing eligible production target tool"),
        (&ungated, &["app"], &[0], "missing eligible production target cli"),
        (
            &foreign,
            &["app", "dep"],
            &[0, 1],
            "plain roots disagree with selected production targets",
        ),
    ] {
        let error = parse(ws, selected, roots).err().unwrap();
        assert!(error.to_string().contains(expected), "{expected}: {error}");
    }
}

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot canonicalize synthetic workspace files")]
fn all_targets_harnesses_follow_test_bench_and_harness_options() {
    let manifest = "[[example]]\nname = \"demo\"\nbench = true\n[[bench]]\nname = \"speed\"\nharness = false\n";
    let targets: [(UnitTarget<'_>, bool); 7] = [
        (LIB, true),
        (("example", "demo", "examples/demo.rs"), false),
        (("example", "other", "examples/other.rs"), false),
        (("test", "it", "tests/it.rs"), true),
        (("test", "slow", "tests/slow.rs"), false),
        (("bench", "speed", "benches/speed.rs"), false),
        (("custom-build", "build-script-build", "build.rs"), false),
    ];
    let specs: Vec<TargetSpec<'_>> = targets.iter().map(|&((kind, name, path), _)| (kind, name, path, &[][..])).collect();
    let ws = Workspace::new(manifest, &specs, &[], false);
    let mut units: Vec<_> = targets
        .iter()
        .map(|&(target, test)| ws.unit("app", target, if target.0 == "custom-build" { "build" } else { "check" }, test, &[]))
        .collect();
    units.push(ws.unit("dep", DEP, "check", true, &[]));
    let roots: Vec<_> = (0..units.len()).collect();
    let selected = BTreeSet::from([ws.id("app")]);
    let plan = Plan::parse(graph(&units, &roots), &ws.packages(), &selected, Phase::AllTargets).unwrap();
    let harnesses: BTreeSet<_> = plan.harnesses.iter().map(|row| (row.target.name.as_str(), row.count)).collect();
    assert_eq!(harnesses, BTreeSet::from([("app", 1), ("demo", 1), ("it", 1)]));
    for (target, jobs) in &plan.harness_jobs {
        let consumers: Vec<_> = jobs.iter().map(|job| &job.consumer.target).collect();
        assert_eq!(consumers, [target]);
    }
    assert_eq!(plan.harness_jobs.len(), 3);
    assert_eq!(plan.jobs.len(), 7);

    for (manifest, harnesses) in [("[lib]\nharness = false\n", 0), ("[lib]\nbench = false\n", 1)] {
        let ws = Workspace::new(manifest, &[LIB_SPEC], &[], false);
        let selected = BTreeSet::from([ws.id("app")]);
        for test in [true, false] {
            let input = graph(&[ws.unit("app", LIB, "check", test, &[])], &[0]);
            let plan = Plan::parse(input, &ws.packages(), &selected, Phase::AllTargets).unwrap();
            assert_eq!(plan.harnesses.len(), harnesses * usize::from(test), "{manifest} test={test}");
        }
    }
}

/// Cargo artifacts for the `app` library and its `dep` producer in a synthetic workspace.
struct BindFixture {
    ws: Workspace,
    compiled: Vec<Artifact>,
    app_output: PathBuf,
    dep_output: PathBuf,
}

impl BindFixture {
    fn new(app_profile: &Value) -> Self {
        let ws = Workspace::new("", &[LIB_SPEC], &[], false);
        let output = |name: &str| {
            let path = ws.root.join("target").join(name);
            write_file(&path, name);
            path
        };
        let app_output = output("libapp.rmeta");
        let dep_output = output("libdep.rmeta");
        let artifact = |package: &str, base: &Path, profile: &Value, output: &Path| {
            json!({
                "reason": "compiler-artifact", "package_id": package, "manifest_path": base.join("Cargo.toml"),
                "target": {"kind": ["lib"], "crate_types": ["lib"], "name": package, "src_path": base.join("src").join("lib.rs"), "test": false},
                "profile": profile, "features": [], "filenames": [output], "fresh": false
            })
        };
        let messages = format!(
            "{}\n{}\n",
            artifact("app", &ws.root, app_profile, &app_output),
            artifact("dep", &ws.root.join("dep"), &unit_profile(), &dep_output)
        );
        let compiled = artifacts(messages.as_bytes()).unwrap();
        Self {
            ws,
            compiled,
            app_output,
            dep_output,
        }
    }

    fn index(&self, producer: Option<EmitMode>) -> CompilerArtifacts<'_> {
        CompilerArtifacts {
            by_output: index_artifacts(&self.compiled).unwrap(),
            modes: BTreeMap::from([
                (std::ptr::from_ref(&self.compiled[0]), Some(EmitMode::Check)),
                (std::ptr::from_ref(&self.compiled[1]), producer),
            ]),
        }
    }

    fn selected(&self) -> BTreeSet<String> {
        BTreeSet::from([self.ws.id("app")])
    }

    fn plan(&self) -> Plan {
        let units = [
            self.ws.unit("app", LIB, "check", false, &[(1, "dep")]),
            self.ws.unit("dep", DEP, "check", false, &[]),
        ];
        Plan::parse(graph(&units, &[0]), &self.ws.packages(), &self.selected(), Phase::Plain).unwrap()
    }

    fn capture(&self, extra: &[&str]) -> Invocation {
        let mut args: Vec<_> = ["--crate-name", "app", "--emit=dep-info,metadata"].map(str::to_owned).to_vec();
        args.push(Path::new("src").join("lib.rs").display().to_string());
        args.push(format!("--extern=dep={}", self.dep_output.display()));
        args.extend(extra.iter().map(|arg| (*arg).to_owned()));
        Invocation {
            manifest_dir: self.ws.root.clone(),
            cwd: self.ws.root.clone(),
            args,
            outputs: BTreeSet::new(),
            unused: BTreeSet::from(["dep".to_owned()]),
        }
    }

    fn declaration(&self, name: &str) -> Declaration {
        Declaration {
            manifest: "Cargo.toml".into(),
            owner: self.ws.id("app"),
            name: name.into(),
            package: name.into(),
            target: None,
            kind: Kind::Normal,
            optional: false,
            default_features: true,
            activators: BTreeSet::new(),
            features: BTreeSet::new(),
            requirement: "*".into(),
            exclusion: None,
            missing_lib: false,
        }
    }

    /// Runs `check` with the declared `dep` dependency (plus `extra` declarations) and a native platform probe.
    fn with_app<R>(&self, extra: &[&str], check: impl FnOnce(&Applicability<'_>) -> R) -> R {
        let declarations: Vec<_> = std::iter::once("dep")
            .chain(extra.iter().copied())
            .map(|name| self.declaration(name))
            .collect();
        let resolve = [Resolution {
            declaration: 0,
            producer: self.ws.id("dep"),
            alias: "dep".into(),
        }];
        let platforms = BTreeMap::from([(
            None,
            PlatformContext {
                tuple: NATIVE.into(),
                cfg: Vec::new(),
            },
        )]);
        check(&Applicability {
            declarations: &declarations,
            resolve: &resolve,
            platforms: Some(&platforms),
        })
    }

    fn bind(&self, records: Vec<CompilerRecord<'_>>, producer: Option<EmitMode>) -> Result<CheckEvidence> {
        self.bind_declared(records, producer, &[])
    }

    fn bind_declared(&self, records: Vec<CompilerRecord<'_>>, producer: Option<EmitMode>, extra: &[&str]) -> Result<CheckEvidence> {
        self.with_app(extra, |app| {
            bind(
                self.plan(),
                records,
                &self.index(producer),
                &self.ws.packages(),
                app,
                &self.selected(),
                Phase::Plain,
            )
        })
    }
}

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot canonicalize synthetic workspace files")]
fn compiler_records_bind_only_to_their_planned_selected_jobs() {
    let fixture = BindFixture::new(&unit_profile());
    let [app, dep] = fixture.compiled.as_slice() else {
        panic!("the fixture reports the app and dep artifacts");
    };
    let record = |capture| vec![(OsString::from("rustc-1"), capture, app)];
    let evidence = fixture
        .bind(
            vec![
                (OsString::from("rustc-1"), fixture.capture(&[]), app),
                (OsString::from("rustc-2"), fixture.capture(&[]), dep),
            ],
            Some(EmitMode::Check),
        )
        .unwrap();
    let [observation] = evidence.observed.as_slice() else {
        panic!("only the selected compiler job is observed: {evidence:?}");
    };
    assert_eq!(observation.id, "0");
    assert_eq!(observation.job.consumer.target.name, "app");
    assert!(!observation.test_harness && !observation.test_compilation);
    let slots: Vec<_> = observation
        .slots
        .iter()
        .map(|slot| (slot.edge.alias.as_str(), slot.members.as_slice(), slot.unused))
        .collect();
    assert_eq!(slots, [("dep", &[0][..], true)]);

    let unsourced = Invocation {
        args: vec!["--crate-name".into(), "app".into()],
        ..fixture.capture(&[])
    };
    let elsewhere = Invocation {
        manifest_dir: fixture.ws.root.join("dep"),
        ..fixture.capture(&[])
    };
    let replayed = vec![
        (OsString::from("rustc-1"), fixture.capture(&[]), app),
        (OsString::from("rustc-2"), fixture.capture(&[]), app),
    ];
    for (records, producer, expected) in [
        (
            Vec::new(),
            Some(EmitMode::Check),
            "plain phase did not cover the requested production target app",
        ),
        (
            record(fixture.capture(&["--test"])),
            Some(EmitMode::Check),
            "rustc --test disagrees",
        ),
        (record(unsourced), Some(EmitMode::Check), "compiler source does not match"),
        (record(elsewhere), Some(EmitMode::Check), "compiler source does not match"),
        (
            record(fixture.capture(&[])),
            Some(EmitMode::Build),
            "missing or ambiguous planned compiler job for app",
        ),
        (
            record(fixture.capture(&["--target=x86_64-unknown-linux-gnu"])),
            Some(EmitMode::Check),
            "missing or ambiguous planned compiler job for app",
        ),
        (replayed, Some(EmitMode::Check), "compiler jobs do not cover"),
    ] {
        let error = fixture.bind(records, producer).err().unwrap();
        assert!(error.to_string().contains(expected), "{expected}: {error}");
    }
}

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot canonicalize synthetic workspace files")]
fn compiler_records_require_known_packages_and_consistent_test_profiles() {
    let mut ghost = BindFixture::new(&unit_profile());
    ghost.compiled[0].package_id = "ghost".into();
    let records = vec![(OsString::from("rustc-1"), ghost.capture(&[]), &ghost.compiled[0])];
    let error = ghost.bind(records, Some(EmitMode::Check)).err().unwrap();
    assert!(error.to_string().contains("absent from resolved metadata"), "{error}");

    let mut untested = unit_profile();
    untested.as_object_mut().unwrap().remove("test");
    let mut tested = unit_profile();
    tested["test"] = json!(true);
    for (profile, expected) in [
        (untested, "Cargo artifact is missing its test profile"),
        (tested, "rustc --test disagrees with Cargo artifact profile for app"),
    ] {
        let fixture = BindFixture::new(&profile);
        let records = vec![(OsString::from("rustc-1"), fixture.capture(&[]), &fixture.compiled[0])];
        let error = fixture.bind(records, Some(EmitMode::Check)).err().unwrap();
        assert!(error.to_string().contains(expected), "{expected}: {error}");
    }
}

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot canonicalize synthetic workspace files")]
fn extern_slots_must_match_planned_edge_modifiers_and_producers() {
    let fixture = BindFixture::new(&unit_profile());
    let plan = fixture.plan();
    let job = &plan.jobs[0];
    let packages = fixture.ws.packages();
    let index = fixture.index(Some(EmitMode::Check));
    let matches =
        |job: &Job, args: &[String], index: &CompilerArtifacts<'_>| extern_matches(job, args, &fixture.ws.root, &packages, index).unwrap();
    let slot = |slot: &str| format!("--extern={slot}={}", fixture.dep_output.display());
    assert!(matches(job, &[slot("dep")], &index));
    assert!(matches(job, &[slot("priv:dep")], &index));
    assert!(matches(job, &[slot("dep")], &fixture.index(None)));
    assert!(!matches(job, &[slot("dep")], &fixture.index(Some(EmitMode::Build))));
    for args in [
        Vec::new(),
        vec![slot("nounused:dep")],
        vec![slot("noprelude:dep")],
        vec![slot("force:dep")],
        vec!["--extern=dep".to_owned()],
        vec![slot("dep"), slot("other")],
        vec![format!("--extern=dep={}", fixture.app_output.display())],
    ] {
        assert!(!matches(job, &args, &index), "{args:?}");
    }

    let mut public = job.clone();
    public.edges[0].public = true;
    assert!(matches(&public, &[slot("dep")], &index));
    assert!(!matches(&public, &[slot("priv:dep")], &index));
    let mut exempt = job.clone();
    exempt.edges[0].no_unused = true;
    exempt.edges[0].no_prelude = true;
    assert!(matches(&exempt, &[slot("nounused,noprelude:dep")], &index));
    assert!(!matches(&exempt, &[slot("nounused:dep")], &index));
    let mut featured = job.clone();
    featured.edges[0].producer.features.insert("extra".into());
    assert!(!matches(&featured, &[slot("dep")], &index));

    let mut proc_macro = job.clone();
    proc_macro.consumer.target.crate_types = vec!["proc-macro".into()];
    let injected = [slot("dep"), "--extern=proc_macro".to_owned()];
    assert!(matches(&proc_macro, &injected, &index));
    // A proc-macro example keeps the kind `example`, but Cargo still injects `proc_macro` for it.
    proc_macro.consumer.target.kind = vec!["example".into()];
    assert!(matches(&proc_macro, &injected, &index));
    assert!(!matches(job, &injected, &index));
    assert!(!matches(&proc_macro, &[slot("dep"), slot("proc_macro")], &index));
    assert!(!matches(&proc_macro, &[slot("dep"), "--extern=priv:proc_macro".to_owned()], &index));
    let mut bare = proc_macro.clone();
    bare.edges.clear();
    assert!(matches(&bare, &["--extern=proc_macro".to_owned()], &index));
    let mut renamed = proc_macro;
    renamed.edges[0].alias = "xyzzy".into();
    assert!(matches(&renamed, &[slot("xyzzy"), "--extern=proc_macro".to_owned()], &index));
}

/// Runs [`extern_matches`] for the planned `app` job after `damage` edits the fixture and returns the extern argument.
fn producer_extern_matches(damage: impl FnOnce(&mut BindFixture) -> String) -> Result<bool> {
    let mut fixture = BindFixture::new(&unit_profile());
    let job = fixture.plan().jobs.remove(0);
    let arg = damage(&mut fixture);
    let index = fixture.index(Some(EmitMode::Check));
    let packages = fixture.ws.packages();
    extern_matches(&job, &[arg], &fixture.ws.root, &packages, &index)
}

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot canonicalize synthetic workspace files")]
fn extern_producers_must_resolve_to_the_planned_artifact() {
    type Damage = Box<dyn FnOnce(&mut BindFixture) -> String>;
    fn dep(fixture: &mut BindFixture) -> String {
        format!("--extern=dep={}", fixture.dep_output.display())
    }
    assert!(producer_extern_matches(dep).unwrap());
    let optimized = producer_extern_matches(|fixture| {
        fixture.compiled[1].profile["opt_level"] = json!("3");
        dep(fixture)
    });
    assert!(!optimized.unwrap());
    let cases: [(&str, Damage); 4] = [
        (
            "Cargo compile profile is missing debuginfo",
            Box::new(|fixture: &mut BindFixture| {
                fixture.compiled[1].profile.as_object_mut().unwrap().remove("debuginfo");
                dep(fixture)
            }),
        ),
        (
            "absent from resolved metadata",
            Box::new(|fixture: &mut BindFixture| {
                fixture.compiled[1].package_id = "ghost".into();
                dep(fixture)
            }),
        ),
        (
            "cannot resolve path",
            Box::new(|fixture: &mut BindFixture| {
                fixture.compiled[1].target.src_path = fixture.ws.root.join("moved.rs");
                dep(fixture)
            }),
        ),
        (
            "cannot resolve path",
            Box::new(|_: &mut BindFixture| "--extern=dep=missing.rlib".to_owned()),
        ),
    ];
    for (expected, damage) in cases {
        let error = producer_extern_matches(damage).err().unwrap();
        assert!(error.to_string().contains(expected), "{expected}: {error}");
    }
}

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot canonicalize synthetic workspace files")]
fn binding_propagates_malformed_arguments_declarations_and_manifests() {
    let fixture = BindFixture::new(&unit_profile());
    let record = |extra: &[&str]| vec![(OsString::from("rustc-1"), fixture.capture(extra), &fixture.compiled[0])];
    for (extra, expected) in [
        (&["--target"][..], "compiler option --target has no value"),
        (&["--extern="], "malformed compiler extern slot"),
    ] {
        let error = fixture.bind(record(extra), Some(EmitMode::Check)).err().unwrap();
        assert!(error.to_string().contains(expected), "{expected}: {error}");
    }
    let error = fixture.bind_declared(record(&[]), Some(EmitMode::Check), &["ghost"]).err().unwrap();
    assert!(error.to_string().contains("plan has no applicable extern"), "{error}");

    let mut job = fixture.plan().jobs.remove(0);
    job.consumer.platform = Some("x86_64-unknown-linux-gnu".into());
    let index = fixture.index(Some(EmitMode::Check));
    let error = fixture
        .with_app(&[], |app| {
            job_matches(
                &job,
                &fixture.compiled[0],
                &fixture.capture(&[]),
                &fixture.ws.packages(),
                &index,
                app,
            )
        })
        .err()
        .unwrap();
    assert!(error.to_string().contains("missing Cargo compiler cfg probe"), "{error}");

    let mut unprofiled = unit_profile();
    unprofiled.as_object_mut().unwrap().remove("opt_level");
    let broken = BindFixture::new(&unprofiled);
    let records = vec![(OsString::from("rustc-1"), broken.capture(&[]), &broken.compiled[0])];
    let error = broken.bind(records, Some(EmitMode::Check)).err().unwrap();
    assert!(error.to_string().contains("Cargo compile profile is missing opt_level"), "{error}");

    write_file(&fixture.ws.root.join("Cargo.toml"), "[package");
    let error = fixture.bind(record(&[]), Some(EmitMode::Check)).err().unwrap();
    assert!(error.to_string().contains("failed to parse"), "{error}");
}

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot canonicalize synthetic workspace files")]
fn package_targets_resolve_sources_relative_to_their_package_or_workspace() {
    let mut ws = Workspace::new("", &[LIB_SPEC], &[], true);
    let outside = tempfile::tempdir().unwrap();
    let foreign = dunce::canonicalize(outside.path()).unwrap().join("foreign.rs");
    write_file(&foreign, "");
    let target = |src_path: PathBuf| CargoTarget {
        kind: vec!["lib".into()],
        crate_types: vec!["lib".into()],
        name: "dep".into(),
        src_path,
        test: false,
    };
    let packages = ws.packages();
    let resolved = |path: PathBuf| packages.target("dep", &target(path)).map(|target| target.source);
    assert_eq!(resolved(ws.root.join("dep").join("src").join("lib.rs")).unwrap(), "src/lib.rs");
    assert_eq!(resolved(ws.root.join("src").join("lib.rs")).unwrap(), "workspace:src/lib.rs");
    assert_eq!(resolved(foreign.clone()).unwrap(), foreign.to_str().unwrap());
    for (id, path, expected) in [
        ("ghost", foreign.clone(), "package absent from resolved metadata"),
        ("dep", ws.root.join("moved.rs"), "cannot resolve path"),
    ] {
        let error = packages.target(id, &target(path)).err().unwrap();
        assert!(error.to_string().contains(expected), "{expected}: {error}");
    }
    let error = packages.target("dep", &target(ws.root.join("moved.rs"))).err().unwrap();
    assert!(error.to_string().contains("moved.rs"), "the failing path is named: {error}");
    let error = portable_path(&ws.root, &foreign).err().unwrap();
    assert!(error.to_string().contains("escapes its declared source root"), "{error}");

    ws.metadata.packages[0].manifest_path = "".into();
    let error = ws.packages().target("dep", &target(foreign)).err().unwrap();
    assert!(error.to_string().contains("package manifest has no parent"), "{error}");
}

#[cfg(windows)]
fn non_unicode(name: &str) -> OsString {
    use std::os::windows::ffi::OsStringExt;
    let mut wide: Vec<u16> = name.encode_utf16().collect();
    wide.push(0xD800);
    OsString::from_wide(&wide)
}

#[cfg(unix)]
fn non_unicode(name: &str) -> OsString {
    use std::os::unix::ffi::OsStringExt;
    let mut bytes = name.as_bytes().to_vec();
    bytes.push(0xFF);
    OsString::from_vec(bytes)
}

#[test]
#[cfg(any(windows, target_os = "linux"))]
#[cfg_attr(miri, ignore = "isolated Miri cannot create non-Unicode file names")]
fn non_unicode_sources_and_target_directories_are_rejected() {
    let ws = Workspace::new("", &[LIB_SPEC], &[], false);
    let odd = ws.root.join(non_unicode("odd"));
    let error = portable_path(&ws.root, &odd.join("lib.rs")).err().unwrap();
    assert!(error.to_string().contains("non-Unicode Cargo source path"), "{error}");
    write_file(&odd, "");
    let source = CargoTarget {
        kind: vec!["lib".into()],
        crate_types: vec!["lib".into()],
        name: "app".into(),
        src_path: odd,
        test: false,
    };
    let error = ws.packages().target("app", &source).err().unwrap();
    assert!(error.to_string().contains("non-Unicode Cargo source path"), "{error}");

    let target = ws.root.join(non_unicode("target"));
    let error = isolate_cargo_build(&mut Command::new("cargo"), &target).err().unwrap();
    assert!(error.to_string().contains("not valid UTF-8"), "{error}");
    let manifest = ws.root.join("Cargo.toml");
    let recipe = Recipe {
        manifest: &manifest,
        selectors: &[],
        executable: Path::new("checker"),
    };
    let app = Applicability {
        declarations: &[],
        resolve: &[],
        platforms: None,
    };
    let selected = BTreeSet::from([ws.id("app")]);
    let error = check(&recipe, &target, &ws.packages(), &selected, &app, Phase::Plain)
        .err()
        .unwrap();
    assert!(error.to_string().contains("not valid UTF-8"), "{error}");
}

#[test]
#[cfg_attr(miri, ignore = "Miri cannot spawn processes")]
fn cargo_commands_select_all_features_and_report_setup_failures() {
    let ws = Workspace::new("", &[LIB_SPEC], &[], false);
    let manifest = ws.root.join("Cargo.toml");
    let selectors = [OsString::from("--package"), OsString::from("app")];
    let recipe = Recipe {
        manifest: &manifest,
        selectors: &selectors,
        executable: Path::new("checker"),
    };
    let args = |command: &Command| command.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>();
    let path = manifest.display().to_string();
    let plain = ["check", "--manifest-path", &path, "--package", "app", "--all-features"];
    assert_eq!(args(&recipe.command(Phase::Plain)), plain);
    let all = [
        "check",
        "--manifest-path",
        &path,
        "--package",
        "app",
        "--all-targets",
        "--all-features",
    ];
    assert_eq!(args(&recipe.command(Phase::AllTargets)), all);
    let target = ws.root.join("target");
    let mut isolated = Command::new("cargo");
    isolate_cargo_build(&mut isolated, &target).unwrap();
    let build = toml_edit::Value::from(target.join("build").to_str().unwrap());
    let config = format!("build.build-dir={build}");
    assert_eq!(
        args(&isolated),
        ["--target-dir", &target.display().to_string(), "--config", &config]
    );

    let missing = || Command::new(ws.root.join("no-such-program"));
    let error = run(&mut missing(), "probe").err().unwrap();
    assert!(error.to_string().contains("could not run probe"), "{error}");
    let error = unit_graph(&mut missing()).err().unwrap();
    assert!(error.to_string().contains("could not run Cargo check unit graph"), "{error}");
    let absent = ws.root.join("absent");
    let error = ordinary_graph(&mut missing(), recipe.executable, &absent).err().unwrap();
    assert!(error.to_string().contains("cannot create Cargo platform probe scope"), "{error}");
    let error = ordinary_doctest_job(&mut missing(), recipe.executable, &absent, &ws.packages(), &ws.id("app"))
        .err()
        .unwrap();
    assert!(error.to_string().contains("cannot create Cargo platform probe scope"), "{error}");
    let app = Applicability {
        declarations: &[],
        resolve: &[],
        platforms: None,
    };
    let selected = BTreeSet::from([ws.id("app")]);
    let error = check(&recipe, &manifest, &ws.packages(), &selected, &app, Phase::Plain)
        .err()
        .unwrap();
    assert!(error.to_string().contains("cannot create compiler capture directory"), "{error}");
    let error = artifacts(b"\xff").err().unwrap();
    assert!(error.to_string().contains("Cargo JSON output is not UTF-8"), "{error}");
}

#[test]
fn unit_graphs_and_their_probes_must_decode_and_cover_every_unit_platform() {
    let error = decode_graph(b"not json").err().unwrap();
    assert!(error.to_string().contains("malformed Cargo unit graph"), "{error}");
    let decoded = decode_graph(br#"{"version":1,"units":[],"roots":[]}"#).unwrap();
    assert_eq!((decoded.version, decoded.units.len()), (1, 0));

    let line = |probe: attest::PlatformProbe| serde_json::to_string(&probe).unwrap();
    let cfg = |target: Option<&str>| {
        line(attest::PlatformProbe::Cfg {
            target: target.map(str::to_owned),
            lines: vec!["unix".into()],
        })
    };
    let records = [line(attest::PlatformProbe::Host(NATIVE.into())), cfg(None), cfg(Some("first"))].join("\n");
    let unit = |platform: Option<&str>| {
        json!({
            "pkg_id": "app", "target": {"kind": ["lib"], "crate_types": ["lib"], "name": "app", "src_path": "src/lib.rs", "test": false},
            "profile": unit_profile(), "platform": platform, "mode": "check", "features": [], "dependencies": []
        })
    };
    let units = [unit(None), unit(Some("first"))];
    let (planned, platforms) = probed_graph(graph(&units, &[0, 1]), Ok(records.clone())).unwrap();
    assert_eq!(planned.units.len(), 2);
    assert_eq!(platform_context(&platforms, Some("first")).unwrap().tuple, "first");

    let missing = std::io::Error::new(std::io::ErrorKind::NotFound, "no log");
    let error = probed_graph(graph(&units, &[0]), Err(missing)).err().unwrap();
    assert!(error.to_string().contains("missing Cargo target-info probes"), "{error}");
    let error = probed_graph(graph(&units, &[0]), Ok(String::new())).err().unwrap();
    assert!(error.to_string().contains("missing Cargo compiler host identity probe"), "{error}");
    let unprobed = [unit(Some("unprobed"))];
    let error = probed_graph(graph(&unprobed, &[0]), Ok(records)).err().unwrap();
    assert!(error.to_string().contains("missing Cargo compiler cfg probe"), "{error}");
}

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot canonicalize synthetic workspace files")]
fn checks_plan_before_running_cargo_and_bind_its_compiler_records() {
    let ws = Workspace::new("", &[("test", "it", "tests/it.rs", &[])], &[], false);
    let packages = ws.packages();
    let selected = BTreeSet::from([ws.id("app")]);
    let app = Applicability {
        declarations: &[],
        resolve: &[],
        platforms: None,
    };
    let captures = ws.root.join("captures");
    fs::create_dir_all(&captures).unwrap();
    let check = |graph: Graph, captures: &Path, messages: Result<&[u8]>| {
        check_with(graph, captures, &packages, &selected, &app, Phase::Plain, || {
            messages.map(<[u8]>::to_vec)
        })
    };

    let mut future = graph(&[], &[]);
    future.version = 2;
    let unreachable = || -> Result<Vec<u8>> { panic!("an unsupported plan must be rejected before running Cargo") };
    let error = check_with(future, &captures, &packages, &selected, &app, Phase::Plain, unreachable).unwrap_err();
    assert!(error.to_string().contains("missing or unsupported Cargo unit graph"), "{error}");
    let error = check(graph(&[], &[]), &captures, Err(ohno::app_err!("cargo check failed"))).unwrap_err();
    assert!(error.to_string().contains("cargo check failed"), "{error}");
    let error = check(graph(&[], &[]), &captures, Ok(b"\xff".as_slice())).unwrap_err();
    assert!(error.to_string().contains("Cargo JSON output is not UTF-8"), "{error}");
    let error = check(graph(&[], &[]), &ws.root.join("absent"), Ok(b"".as_slice())).unwrap_err();
    assert!(error.to_string().contains("cannot read compiler captures"), "{error}");
    let rmeta = ws.root.join("libapp.rmeta");
    write_file(&rmeta, "");
    let artifact = json!({
        "reason": "compiler-artifact", "package_id": "app", "manifest_path": ws.root.join("Cargo.toml"),
        "target": {"kind": ["lib"], "crate_types": ["lib"], "name": "app", "src_path": ws.root.join("src/lib.rs"), "test": false},
        "profile": {"test": false}, "features": [], "filenames": [rmeta], "fresh": false
    })
    .to_string();
    let error = check(graph(&[], &[]), &captures, Ok(artifact.as_bytes())).unwrap_err();
    assert!(
        error.to_string().contains("unexpected compiler records for empty Cargo plain plan"),
        "{error}"
    );

    let evidence = check(graph(&[], &[]), &captures, Ok(b"".as_slice())).unwrap();
    assert_eq!(evidence.phase, Phase::Plain);
    assert!(evidence.observed.is_empty() && evidence.expected.is_empty() && evidence.harnesses.is_empty());
}

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot canonicalize synthetic workspace files")]
fn plan_units_resolve_against_metadata_profiles_and_manifests() {
    let ws = Workspace::new("", &[LIB_SPEC], &[], false);
    let selected = BTreeSet::from([ws.id("app")]);
    let parse = |ws: &Workspace, units: &[Value], phase| Plan::parse(graph(units, &[0]), &ws.packages(), &selected, phase);
    let mut unprofiled = ws.unit("app", LIB, "check", false, &[]);
    unprofiled["profile"].as_object_mut().unwrap().remove("opt_level");
    for (unit, expected) in [
        (ws.unit("ghost", LIB, "check", false, &[]), "package absent from resolved metadata"),
        (unprofiled, "Cargo compile profile is missing opt_level"),
    ] {
        let error = parse(&ws, &[unit], Phase::Plain).err().unwrap();
        assert!(error.to_string().contains(expected), "{expected}: {error}");
    }

    let aliased = [
        ws.unit("app", LIB, "check", false, &[(1, "zeta"), (1, "alpha")]),
        ws.unit("dep", DEP, "check", false, &[]),
    ];
    let plan = parse(&ws, &aliased, Phase::Plain).unwrap();
    let sorted: Vec<_> = plan.jobs[0].edges.iter().map(|edge| edge.alias.as_str()).collect();
    assert_eq!(sorted, ["alpha", "zeta"]);

    let mut moved = Workspace::new("", &[LIB_SPEC], &[], false);
    moved.metadata.packages[1].targets[0].src_path =
        cargo_metadata::camino::Utf8PathBuf::from_path_buf(moved.root.join("moved.rs")).unwrap();
    let error = parse(&moved, &[moved.unit("app", LIB, "check", false, &[])], Phase::Plain)
        .err()
        .unwrap();
    assert!(error.to_string().contains("cannot resolve path"), "{error}");

    write_file(&ws.root.join("Cargo.toml"), "[package");
    let error = parse(&ws, &[ws.unit("app", LIB, "check", true, &[])], Phase::AllTargets)
        .err()
        .unwrap();
    assert!(error.to_string().contains("failed to parse"), "{error}");
}

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot canonicalize synthetic workspace files")]
fn plain_roots_match_metadata_targets_by_package_kind_and_name() {
    let parse = |ws: &Workspace, selected: &[&str], units: &[Value], roots: &[usize]| {
        let selected = selected.iter().map(|package| ws.id(package)).collect();
        Plan::parse(graph(units, roots), &ws.packages(), &selected, Phase::Plain)
    };
    let cli = ("bin", "cli", "src/main.rs");
    let dep_gated = Workspace::new("", &[LIB_SPEC, ("bin", "cli", "src/main.rs", &["dep/feature"])], &[], false);
    let units = [
        dep_gated.unit("app", LIB, "check", false, &[]),
        dep_gated.unit("app", cli, "check", false, &[]),
    ];
    let plan = parse(&dep_gated, &["app"], &units, &[0, 1]).unwrap();
    let roots: BTreeSet<_> = plan.plain_roots.iter().map(|job| job.consumer.target.name.as_str()).collect();
    assert_eq!(roots, BTreeSet::from(["app", "cli"]));

    // Cargo builds libraries even when they declare required features.
    let gated_lib = Workspace::new(
        "",
        &[
            ("lib", "app", "src/lib.rs", &["missing", "dep/feature"]),
            ("bin", "cli", "src/main.rs", &[]),
        ],
        &[],
        false,
    );
    let after_gated = Workspace::new(
        "",
        &[
            ("bin", "tool", "src/bin/tool.rs", &["missing"]),
            LIB_SPEC,
            ("bin", "cli", "src/main.rs", &[]),
        ],
        &[],
        false,
    );
    let other_kind = Workspace::new("", &[LIB_SPEC, ("bin", "app", "src/main.rs", &[])], &[], false);
    let other_package = Workspace::new("", &[("lib", "dep", "src/lib.rs", &[])], &[], true);
    let other_name = Workspace::new(
        "",
        &[
            LIB_SPEC,
            ("bin", "cli", "src/main.rs", &[]),
            ("bin", "tool", "src/bin/tool.rs", &[]),
        ],
        &[],
        false,
    );
    for (ws, selected, units, roots, expected) in [
        (
            &gated_lib,
            &["app"][..],
            vec![gated_lib.unit("app", cli, "check", false, &[])],
            &[0][..],
            "app",
        ),
        (
            &after_gated,
            &["app"],
            vec![after_gated.unit("app", LIB, "check", false, &[])],
            &[0],
            "cli",
        ),
        (
            &other_kind,
            &["app"],
            vec![other_kind.unit("app", LIB, "check", false, &[])],
            &[0],
            "app",
        ),
        (
            &other_package,
            &["app", "dep"],
            vec![other_package.unit("dep", DEP, "check", false, &[])],
            &[0],
            "dep",
        ),
        (
            &other_name,
            &["app"],
            vec![
                other_name.unit("app", LIB, "check", false, &[]),
                other_name.unit("app", cli, "check", false, &[]),
            ],
            &[0, 1],
            "tool",
        ),
    ] {
        let error = parse(ws, selected, &units, roots).err().unwrap();
        let expected = format!("missing eligible production target {expected}");
        assert!(error.to_string().contains(&expected), "{expected}: {error}");
    }
}

#[test]
fn observations_are_numbered_canonically_and_harnesses_must_be_planned() {
    let app = Applicability {
        declarations: &[],
        resolve: &[],
        platforms: None,
    };
    let (plan, mut check) = plan_fixture();
    check.observed.reverse();
    let error = check.validate(&app, false).unwrap_err();
    assert!(error.to_string().contains("duplicate or wrong-phase compiler job 1"), "{error}");
    canonicalize_observations(&mut check.observed);
    let order: Vec<_> = check
        .observed
        .iter()
        .map(|observation| (observation.id.as_str(), observation.job.consumer.target.kind[0].as_str()))
        .collect();
    assert_eq!(order, [("0", "bin"), ("1", "lib")]);
    check.validate(&app, false).unwrap();
    plan.verify_observations(&check.observed).unwrap();

    let mut stray = check.observed.clone();
    stray[0].test_harness = true;
    let error = plan.verify_observations(&stray).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("actual harness does not match the requested Cargo job bucket for app"),
        "{error}"
    );

    let mut contradictory = check.observed[0].clone();
    contradictory.test_harness = true;
    let error = slots_for(&app, &contradictory).err().unwrap();
    assert!(error.to_string().contains("is not a test compilation"), "{error}");
    let mut ambiguous = check.observed[0].clone();
    let edge = Edge {
        alias: "dep".into(),
        producer: ambiguous.job.consumer.clone(),
        public: false,
        no_prelude: false,
        no_unused: false,
    };
    ambiguous.job.edges = vec![edge.clone(), Edge { public: true, ..edge }];
    let error = slots_for(&app, &ambiguous).err().unwrap();
    assert!(error.to_string().contains("ambiguous planned extern dep"), "{error}");
}

#[test]
fn panic_and_platform_selection_need_unambiguous_compiler_options() {
    let job = |profile: &str| {
        let mut job = plan_fixture().0.jobs.remove(0);
        job.consumer.plan_profile = profile.into();
        job
    };
    let abort = job(r#"{"panic":"abort"}"#);
    let unwind = job(r#"{"panic":"unwind"}"#);
    assert_eq!(planned_panic(&abort), Some(PanicStrategy::Abort));
    assert_eq!(planned_panic(&job("{}")), None);
    assert_eq!(planned_panic(&job("not json")), None);
    assert!(panic_distinguishes([&abort, &unwind]));
    assert!(panic_distinguishes([&unwind, &abort]));
    let unspecified = job("{}");
    for jobs in [
        vec![&abort, &abort],
        vec![&unwind, &unwind],
        vec![&abort, &unwind, &unspecified],
        Vec::new(),
    ] {
        assert!(!panic_distinguishes(jobs.iter().copied()), "{jobs:?}");
    }

    let cfg = |text: &str| text.parse::<cargo_platform::Cfg>().unwrap();
    let defaults = [cfg(r#"target_os = "linux""#), cfg(r#"panic = "unwind""#)];
    assert_eq!(default_unwind(&defaults), Some(PanicStrategy::Unwind));
    for cfg in [
        Vec::new(),
        vec![cfg(r#"panic = "abort""#)],
        vec![cfg(r#"panic = "unwind""#), cfg(r#"panic = "abort""#)],
        vec![cfg("unix")],
    ] {
        assert_eq!(default_unwind(&cfg), None, "{cfg:?}");
    }

    let args = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
    assert!(compiler_platform_matches(&args(&["--target", "linux"]), Some("linux")).unwrap());
    assert!(compiler_platform_matches(&[], None).unwrap());
    assert!(!compiler_platform_matches(&args(&["--target=linux"]), None).unwrap());
    assert!(!compiler_platform_matches(&args(&["--target=linux", "--target=linux"]), Some("linux")).unwrap());
    for (args, expected) in [
        (args(&["--target"]), Some("linux")),
        (args(&["--target="]), None),
        (Vec::new(), Some("")),
    ] {
        assert!(compiler_platform_matches(&args, expected).is_err(), "{args:?} {expected:?}");
    }

    let document: toml_edit::DocumentMut = "bin = 5\n".parse().unwrap();
    let target = Target {
        package: "app".into(),
        kind: vec!["bin".into()],
        crate_types: vec!["bin".into()],
        name: "cli".into(),
        source: "src/main.rs".into(),
    };
    assert_eq!(target_option(&document, &target, "harness"), None);
}

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot read synthetic capture directories")]
fn compiler_captures_bind_once_to_indexed_artifacts() {
    let fixture = BindFixture::new(&unit_profile());
    let root = &fixture.ws.root;
    let captures = root.join("captures");
    let error = compiler_records(&fixture.compiled, &captures).err().unwrap();
    assert!(error.to_string().contains("cannot read compiler captures"), "{error}");
    let capture = json!({
        "manifest_dir": root, "cwd": root, "args": ["--emit=metadata"],
        "outputs": [root.join("missing").join("app.d"), fixture.app_output], "unused": []
    })
    .to_string();
    write_file(&captures.join("rustc-1"), &capture);
    // A nested Cargo run by a build script, with its own target directory, may rebuild an outer package.
    let nested = root.join("target").join("nested").join("deps");
    fs::create_dir_all(&nested).unwrap();
    let foreign = json!({
        "manifest_dir": root, "cwd": root, "args": ["--emit=metadata"],
        "outputs": [nested.join("libapp.rmeta"), root.join("missing").join("libapp.d")], "unused": []
    });
    write_file(&captures.join("rustc-0"), &foreign.to_string());
    let (records, index) = compiler_records(&fixture.compiled, &captures).unwrap();
    let [(id, _, artifact)] = records.as_slice() else {
        panic!("one capture produces one record");
    };
    assert_eq!(id.to_str(), Some("rustc-1"));
    assert!(std::ptr::eq(*artifact, &raw const fixture.compiled[0]));
    assert_eq!(index.modes.values().collect::<Vec<_>>(), [&Some(EmitMode::Check)]);
    fs::remove_file(captures.join("rustc-0")).unwrap();

    let second = captures.join("rustc-2");
    for (contents, expected) in [
        (capture.as_str(), "fresh or replayed compiler artifact for app"),
        ("not json", "cannot decode compiler capture"),
    ] {
        write_file(&second, contents);
        let error = compiler_records(&fixture.compiled, &captures).err().unwrap();
        assert!(error.to_string().contains(expected), "{expected}: {error}");
    }
    fs::remove_file(&second).unwrap();
    fs::create_dir(&second).unwrap();
    let error = compiler_records(&fixture.compiled, &captures).err().unwrap();
    assert!(error.to_string().contains("cannot read compiler capture"), "{error}");
    fs::remove_dir(&second).unwrap();
    write_file(&second, &capture.replace("libapp.rmeta", "unbound.rmeta"));
    let error = compiler_records(&fixture.compiled, &captures).err().unwrap();
    assert!(error.to_string().contains("cannot bind distinct compiler output"), "{error}");
    fs::remove_file(&second).unwrap();

    let mut fresh = fixture.compiled;
    fresh[0].fresh = true;
    let error = compiler_records(&fresh, &captures).err().unwrap();
    assert!(error.to_string().contains("fresh or replayed compiler artifact for app"), "{error}");

    let mut duplicate = BindFixture::new(&unit_profile());
    duplicate.compiled[1].filenames = duplicate.compiled[0].filenames.clone();
    let error = compiler_records(&duplicate.compiled, &captures).err().unwrap();
    assert!(error.to_string().contains("more than once"), "{error}");
    duplicate.compiled[1].filenames = vec![root.join("missing.rmeta")];
    let error = compiler_records(&duplicate.compiled, &captures).err().unwrap();
    assert!(error.to_string().contains("cannot resolve path"), "{error}");
}

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot canonicalize synthetic workspace files")]
fn doctest_captures_bind_to_the_planned_platform_and_externs() {
    let fixture = BindFixture::new(&unit_profile());
    let job = fixture.plan().jobs.remove(0);
    let packages = fixture.ws.packages();
    let doctest = |args: &[String]| -> crate::doctests::Compilation {
        serde_json::from_value(json!({"id": "doctest-1", "cwd": fixture.ws.root, "args": args, "unused": [], "success": true})).unwrap()
    };
    let externs = format!("--extern=dep={}", fixture.dep_output.display());
    let native = ["--target".to_owned(), NATIVE.to_owned(), externs.clone()];
    let observed = fixture
        .with_app(&[], |app| bind_doctest(&job, doctest(&native), &fixture.compiled, &packages, app))
        .unwrap();
    assert_eq!((observed.id.as_str(), observed.phase), ("doctest-1", Phase::Doctests));
    assert!(observed.test_compilation && !observed.test_harness);
    assert_eq!(
        observed.slots.iter().map(|slot| slot.edge.alias.as_str()).collect::<Vec<_>>(),
        ["dep"]
    );
    let error = fixture
        .with_app(&[], |app| {
            bind_doctest(&job, doctest(&[externs]), &fixture.compiled, &packages, app)
        })
        .err()
        .unwrap();
    assert!(error.to_string().contains("cannot bind doctest externs"), "{error}");
    let error = fixture
        .with_app(&[], |app| {
            bind_doctest(&job, doctest(&native[..2]), &fixture.compiled, &packages, app)
        })
        .err()
        .unwrap();
    assert!(error.to_string().contains("cannot bind doctest externs"), "{error}");
    let harness = [native.as_slice(), &["--test".to_owned()]].concat();
    let observed = fixture
        .with_app(&[], |app| bind_doctest(&job, doctest(&harness), &fixture.compiled, &packages, app))
        .unwrap();
    assert!(observed.test_harness);
    let missing = format!("--extern=dep={}", fixture.ws.root.join("missing.rmeta").display());
    for (args, expected) in [
        (vec!["--target".to_owned()], "compiler option --target has no value"),
        (vec!["--target".to_owned(), NATIVE.to_owned(), missing], "cannot resolve path"),
    ] {
        let error = fixture
            .with_app(&[], |app| bind_doctest(&job, doctest(&args), &fixture.compiled, &packages, app))
            .err()
            .unwrap();
        assert!(error.to_string().contains(expected), "{expected}: {error}");
    }
    let mut build_script = job.clone();
    build_script.consumer.target.kind = vec!["custom-build".to_owned()];
    let error = fixture
        .with_app(&[], |app| {
            bind_doctest(&build_script, doctest(&native), &fixture.compiled, &packages, app)
        })
        .err()
        .unwrap();
    assert!(error.to_string().contains("build script app is not a test consumer"), "{error}");

    let mut duplicate = BindFixture::new(&unit_profile());
    duplicate.compiled[1].filenames = duplicate.compiled[0].filenames.clone();
    let platforms = Platforms::new();
    for (artifacts, platforms, expected) in [
        (&duplicate.compiled, Some(&platforms), "more than once"),
        (&fixture.compiled, None, "missing Cargo compiler platforms for compiler evidence"),
        (&fixture.compiled, Some(&platforms), "missing Cargo compiler cfg probe"),
    ] {
        let app = Applicability {
            declarations: &[],
            resolve: &[],
            platforms,
        };
        let error = bind_doctest(&job, doctest(&native), artifacts, &packages, &app).err().unwrap();
        assert!(error.to_string().contains(expected), "{expected}: {error}");
    }
}

#[test]
#[cfg_attr(miri, ignore = "isolated Miri cannot canonicalize and read synthetic outputs")]
fn compiler_outputs_bind_to_one_artifact_or_an_identical_executable_copy() {
    let fixture = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(fixture.path()).unwrap();
    let file = |name: &str, contents: &str| {
        let path = root.join(name);
        write_file(&path, contents);
        path
    };
    let exe = |name: &str| format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let first = file(&exe("out/first"), "one");
    let twin = file(&exe("out/twin"), "one");
    let second = file(&exe("out/second"), "two");
    let rlib = file("out/liblib.rlib", "lib");
    let directory = root.join(exe("bin/directory"));
    fs::create_dir_all(&directory).unwrap();
    let artifact = |name: &str, output: &Path| {
        json!({
            "reason": "compiler-artifact", "package_id": name, "manifest_path": root.join("Cargo.toml"),
            "target": {"kind": ["bin"], "crate_types": ["bin"], "name": name, "src_path": root.join("main.rs"), "test": false},
            "profile": {"test": false}, "features": [], "filenames": [output], "fresh": false
        })
        .to_string()
    };
    let messages = [
        ("first", &first),
        ("twin", &twin),
        ("second", &second),
        ("lib", &rlib),
        ("directory", &directory),
    ]
    .map(|(name, output)| artifact(name, output))
    .join("\n");
    let compiled = artifacts(messages.as_bytes()).unwrap();
    let index = index_artifacts(&compiled).unwrap();
    let bind = |outputs: &[PathBuf]| {
        let capture: Invocation = serde_json::from_value(json!({
            "manifest_dir": root, "cwd": root, "args": [], "outputs": outputs, "unused": []
        }))
        .unwrap();
        bind_output(&capture, &index).map(|artifact| artifact.target.name.clone())
    };
    let bound = |outputs: &[PathBuf]| bind(outputs).ok();
    assert_eq!(bound(std::slice::from_ref(&first)).as_deref(), Some("first"));
    assert_eq!(bound(&[root.join("a-missing"), rlib.clone()]).as_deref(), Some("lib"));
    let error = bind(&[first, rlib]).unwrap_err();
    assert!(error.to_string().contains("cannot bind distinct compiler output"), "{error}");
    assert_eq!(bound(&[file(&exe("out/copy-two"), "two")]).as_deref(), Some("second"));
    for copy in [
        file(&exe("other/copy-two"), "two"),
        file(&exe("out/copy-lib"), "lib"),
        file("out/copy-lib.rlib", "lib"),
    ] {
        assert_eq!(bound(std::slice::from_ref(&copy)), None, "{copy:?}");
    }
    let error = bind(&[file(&exe("bin/copy"), "one")]).unwrap_err();
    assert!(error.to_string().contains("cannot read Cargo executable"), "{error}");
    let unreadable = root.join(exe("out/unreadable"));
    fs::create_dir_all(&unreadable).unwrap();
    let error = bind(&[unreadable]).unwrap_err();
    assert!(error.to_string().contains("cannot read rustc executable"), "{error}");
}
