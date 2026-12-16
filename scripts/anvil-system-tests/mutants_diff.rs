// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::path::Path;
use std::process::Command;

fn install_probes(root: &Path) {
    let source = root.join("probe.rs");
    let proxy = root.join(format!("cargo{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(
        &source,
        r#"
use std::{env, fs, process};
fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args[0] == "diff" {
        fs::write("git-args", args.join("\n")).unwrap();
        let file = args.iter().find_map(|arg| arg.strip_prefix("--output=")).unwrap();
        fs::write(file, "diff payload").unwrap();
        process::exit(env::var("PROBE_GIT_EXIT").unwrap().parse().unwrap());
    }
    assert_eq!(args[0], "+stable");
    assert_eq!(args[1], "gamma");
    fs::write("gamma-args", args.join("\n")).unwrap();
    let file = &args[args.iter().position(|arg| arg == "--in-diff").unwrap() + 1];
    assert_eq!(fs::read_to_string(file).unwrap(), "diff payload");
    eprintln!("gamma campaign diagnostic");
    process::exit(env::var("PROBE_GAMMA_EXIT").unwrap().parse().unwrap());
}
"#,
    )
    .unwrap();
    let compiled = Command::new("rustc")
        .arg("--crate-name=mutation_recipe_probe")
        .arg(&source)
        .arg("-o")
        .arg(&proxy)
        .output()
        .unwrap();
    assert!(compiled.status.success(), "{}", String::from_utf8_lossy(&compiled.stderr));
    std::fs::copy(&proxy, root.join(format!("git{}", std::env::consts::EXE_SUFFIX))).unwrap();
}

fn main() {
    let root = std::path::PathBuf::from(std::env::args_os().nth(1).unwrap());
    install_probes(&root);
    let path =
        std::env::join_paths(std::iter::once(root.clone()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap()))).unwrap();
    let diff = root.join("transient O'Brien & $diff.patch");
    let recipes = format!(
        "set windows-shell := [\"pwsh\", \"-NoProfile\", \"-NonInteractive\", \"-Command\"]\n\
         anvil_impact_mode := \"off\"\n\
         anvil_impact_input_dir := \"impact\"\n\
         anvil_base_ref := \"base'&$ref\"\n\
         anvil_stable_toolchain_arg := \"+stable\"\n\
         {}\n{}\n\
         anvil-mutants-diff-validate-prereqs:\n\
         anvil-impact:\n",
        include_str!("../../crates/cargo-anvil/templates/justfiles/anvil/checks/mutants-diff.just"),
        include_str!("../../crates/cargo-anvil/templates/justfiles/anvil/helpers/checks/mutants-diff.just"),
    );
    std::fs::write(root.join("Justfile"), recipes).unwrap();
    std::fs::create_dir(root.join("impact")).unwrap();
    std::fs::write(root.join("impact/affected.packages"), "").unwrap();
    for (name, git_exit, gamma_exit, skip, github, success) in [
        ("successful campaign", "0", "0", false, false, true),
        ("gamma failure", "0", "37", false, false, false),
        ("Git failure", "23", "0", false, false, false),
        ("empty impact selection", "0", "0", true, false, true),
        ("GitHub artifacts", "0", "0", false, true, true),
    ] {
        eprintln!("Scenario: {name}");
        let output = Command::new("just")
            .current_dir(&root)
            .args(["--color", "never", "--set", "anvil_mutants_diff_file"])
            .arg(&diff)
            .args([
                "--set",
                "anvil_impact_mode",
                if skip { "consume" } else { "off" },
                "anvil-mutants-diff",
            ])
            .env("PATH", &path)
            .env("PROBE_GIT_EXIT", git_exit)
            .env("PROBE_GAMMA_EXIT", gamma_exit)
            .env("GITHUB_ACTIONS", github.to_string())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), success, "{name}: {stderr}");
        assert_eq!(diff.exists(), !success, "{name}: {stderr}");
        if diff.exists() {
            std::fs::remove_file(&diff).unwrap();
        }
        if skip {
            assert!(!root.join("git-args").exists(), "{name}: Git must not run");
            assert!(!root.join("gamma-args").exists(), "{name}: gamma must not run");
            continue;
        }
        let git_args = std::fs::read_to_string(root.join("git-args")).unwrap();
        let output_arg = format!("--output={}", diff.display());
        assert_eq!(
            git_args.lines().collect::<Vec<_>>(),
            [
                "diff",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "base'&$ref",
                &output_arg,
                "--",
                ".",
                ":(exclude)scripts/publish-gh-release.rs",
            ],
            "{name}: Git arguments"
        );
        std::fs::remove_file(root.join("git-args")).unwrap();
        if git_exit != "0" {
            assert!(!root.join("gamma-args").exists(), "{name}: Git failure must stop gamma");
            continue;
        }
        let gamma_args = std::fs::read_to_string(root.join("gamma-args")).unwrap();
        let mut expected = vec![
            "+stable",
            "gamma",
            "run",
            "--workspace",
            "--in-diff",
            diff.to_str().unwrap(),
            "--min-score",
            "100",
            "--max-flaky",
            "0",
            "--update-hints",
        ];
        if github {
            expected.extend(["--artifact-dir", "target/cargo-gamma"]);
        }
        assert_eq!(gamma_args.lines().collect::<Vec<_>>(), expected, "{name}: gamma arguments");
        assert!(stderr.lines().any(|line| line == "gamma campaign diagnostic"), "{name}: {stderr}");
        assert!(!stderr.contains("NativeCommandExitException"), "{name}: {stderr}");
        std::fs::remove_file(root.join("gamma-args")).unwrap();
    }
}
