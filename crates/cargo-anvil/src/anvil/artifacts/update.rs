// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Shared update runner script emitted for every backend selection.
//!
//! The runner reads the managing tool from `.anvil/manifest.toml` (or legacy
//! `.anvil.lock`), queries its Cargo registry with `cargo info`, installs the
//! exact target version into an isolated root, runs `cargo <tool>`, commits the
//! result into a single-commit Git bundle, and optionally runs a validation
//! recipe without holding writer credentials.
//!
//! # Examples
//!
//! ```
//! use cargo_anvil::Catalog;
//! use cargo_anvil::artifacts::update;
//!
//! let catalog = Catalog::anvil()
//!     .into_builder()
//!     .replace_artifact(update::script().with_body("# custom runner\n"))
//!     .build()
//!     .expect("update::script replaces an existing catalog artifact");
//! assert!(
//!     catalog
//!         .artifacts()
//!         .iter()
//!         .any(|a| a.body() == "# custom runner\n")
//! );
//! ```

use crate::catalog::Artifact;

/// Embedded body of the shared Anvil update runner script.
const UPDATE_SCRIPT: &str = include_str!("../../../templates/anvil/update.ps1");

/// Shared update runner script, emitted at `.anvil/update.ps1`.
///
/// Downstream catalogs inherit this ungated file automatically and can replace
/// or drop it through [`crate::CatalogBuilder`].
///
/// # Examples
///
/// ```
/// use cargo_anvil::artifacts::update;
///
/// let runner = update::script();
/// assert!(runner.body().contains("Read-AnvilManifestIdentity"));
/// ```
#[must_use]
pub fn script() -> Artifact {
    Artifact::owned_file(".anvil/update.ps1", UPDATE_SCRIPT)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::path::Path;
    use std::process::{Command, Output};

    use serde_json::Value;
    use tempfile::TempDir;

    use super::*;

    fn write_file(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    fn init_git_repo(root: &Path) -> String {
        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(root)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
                .output()
                .expect("git must be installed");
            assert!(
                out.status.success(),
                "git {:?} failed:\nstdout: {}\nstderr: {}",
                args,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run_git(&["init", "-b", "main"]);
        run_git(&["add", "-A"]);
        run_git(&["-c", "commit.gpgsign=false", "commit", "-m", "initial"]);
        run_git(&["rev-parse", "HEAD"])
    }

    fn install_fake_tools(bin_dir: &Path) {
        fs::create_dir_all(bin_dir).unwrap();
        #[cfg(windows)]
        {
            write_file(
                &bin_dir.join("cargo.cmd"),
                concat!(
                    "@echo off\r\n",
                    "setlocal enabledelayedexpansion\r\n",
                    "if defined FAKE_CARGO_LOG echo %*>>\"%FAKE_CARGO_LOG%\"\r\n",
                    "if \"%~1\"==\"info\" (\r\n",
                    "  if exist Cargo.toml (\r\n",
                    "    echo unexpected Cargo.toml in probe dir 1>&2\r\n",
                    "    exit /b 9\r\n",
                    "  )\r\n",
                    "  echo %~2\r\n",
                    "  echo version: %FAKE_LATEST%\r\n",
                    "  exit /b 0\r\n",
                    ")\r\n",
                    "if \"%~1\"==\"install\" (\r\n",
                    "  exit /b 0\r\n",
                    ")\r\n",
                    "if \"%~1\"==\"demoforge\" (\r\n",
                    "  echo updated > generated.txt\r\n",
                    "  if defined FAKE_EMIT_PROPOSAL echo proposed > custom.yml.anvil-proposed\r\n",
                    "  exit /b 0\r\n",
                    ")\r\n",
                    "echo unexpected cargo invocation: %* 1>&2\r\n",
                    "exit /b 2\r\n",
                ),
            );
            write_file(
                &bin_dir.join("just.cmd"),
                concat!(
                    "@echo off\r\n",
                    "if defined FAKE_JUST_LOG echo %1 ANVIL_IMPACT=%ANVIL_IMPACT%>>\"%FAKE_JUST_LOG%\"\r\n",
                    "exit /b %FAKE_JUST_EXIT%\r\n",
                ),
            );
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let cargo_path = bin_dir.join("cargo");
            write_file(
                &cargo_path,
                concat!(
                    "#!/bin/sh\n",
                    "set -eu\n",
                    "if [ -n \"${FAKE_CARGO_LOG:-}\" ]; then printf '%s\\n' \"$*\" >> \"$FAKE_CARGO_LOG\"; fi\n",
                    "case \"$1\" in\n",
                    "  info)\n",
                    "    if [ -f Cargo.toml ]; then\n",
                    "      echo 'unexpected Cargo.toml in probe dir' >&2\n",
                    "      exit 9\n",
                    "    fi\n",
                    "    printf '%s\\nversion: %s\\n' \"$2\" \"$FAKE_LATEST\"\n",
                    "    ;;\n",
                    "  install)\n",
                    "    exit 0\n",
                    "    ;;\n",
                    "  demoforge)\n",
                    "    printf 'updated\\n' > generated.txt\n",
                    "    if [ -n \"${FAKE_EMIT_PROPOSAL:-}\" ]; then printf 'proposed\\n' > custom.yml.anvil-proposed; fi\n",
                    "    ;;\n",
                    "  *)\n",
                    "    echo \"unexpected cargo invocation: $*\" >&2\n",
                    "    exit 2\n",
                    "    ;;\n",
                    "esac\n",
                ),
            );
            fs::set_permissions(&cargo_path, fs::Permissions::from_mode(0o755)).unwrap();

            let just_path = bin_dir.join("just");
            write_file(
                &just_path,
                concat!(
                    "#!/bin/sh\n",
                    "set -eu\n",
                    "if [ -n \"${FAKE_JUST_LOG:-}\" ]; then printf '%s ANVIL_IMPACT=%s\\n' \"$1\" \"${ANVIL_IMPACT:-}\" >> \"$FAKE_JUST_LOG\"; fi\n",
                    "exit \"${FAKE_JUST_EXIT:-0}\"\n",
                ),
            );
            fs::set_permissions(&just_path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn run_update_script(script_path: &Path, args: &[&str], bin_dir: &Path, envs: &[(&str, &str)]) -> Output {
        let mut path_entries = vec![bin_dir.to_path_buf()];
        if let Some(existing) = std::env::var_os("PATH") {
            path_entries.extend(std::env::split_paths(&existing));
        }
        let joined_path: OsString = std::env::join_paths(path_entries).unwrap();
        let mut cmd = Command::new("pwsh");
        cmd.args(["-NoLogo", "-NoProfile", "-File"])
            .arg(script_path)
            .args(args)
            .env("PATH", joined_path);
        for (key, value) in envs {
            cmd.env(key, value);
        }
        cmd.output().expect("pwsh must be available to run .anvil/update.ps1")
    }

    #[test]
    fn script_artifact_is_ungated_and_uses_expected_path() {
        let Artifact::OwnedFile(spec) = script() else {
            panic!("update script must be an owned file");
        };
        assert_eq!(spec.path, ".anvil/update.ps1");
        assert_eq!(spec.gate, None);
    }

    #[test]
    #[cfg_attr(miri, ignore = "uses filesystem and subprocesses; miri isolation forbids them")]
    fn detect_derives_flavor_from_manifest_and_respects_registry() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let bin = tmp.path().join("bin");
        let cargo_log = tmp.path().join("cargo.log");
        install_fake_tools(&bin);
        write_file(&repo.join(".anvil/update.ps1"), UPDATE_SCRIPT);
        write_file(
            &repo.join(".anvil/manifest.toml"),
            "version = 2\ntool = \"demoforge\"\ntool_version = \"1.2.3\"\n",
        );
        write_file(&repo.join("Cargo.toml"), "[package]\nname = \"sample\"\nversion = \"0.1.0\"\n");

        let out = run_update_script(
            &repo.join(".anvil/update.ps1"),
            &[
                "-Action",
                "detect",
                "-RepositoryRoot",
                repo.to_str().unwrap(),
                "-Registry",
                "private-feed",
            ],
            &bin,
            &[("FAKE_LATEST", "1.4.0"), ("FAKE_CARGO_LOG", cargo_log.to_str().unwrap())],
        );
        assert!(
            out.status.success(),
            "detect failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["tool"], "demoforge");
        assert_eq!(report["package"], "cargo-demoforge");
        assert_eq!(report["registry"], "private-feed");
        assert_eq!(report["current_version"], "1.2.3");
        assert_eq!(report["latest_version"], "1.4.0");
        assert_eq!(report["update_available"], true);
        assert_eq!(report["branch"], "anvil/update-cargo-demoforge-1.4.0");
        assert_eq!(report["pr_title"], "chore(anvil): update cargo-demoforge to 1.4.0");
        let logged = fs::read_to_string(&cargo_log).unwrap();
        assert!(
            logged.contains("info cargo-demoforge --color never --registry private-feed"),
            "{logged}"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "uses filesystem and subprocesses; miri isolation forbids them")]
    fn detect_supports_legacy_lock_and_refuses_downgrade_or_conflict() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let bin = tmp.path().join("bin");
        install_fake_tools(&bin);
        write_file(&repo.join(".anvil/update.ps1"), UPDATE_SCRIPT);
        write_file(
            &repo.join(".anvil.lock"),
            "version = 2\ntool = \"demoforge\"\ntool_version = \"2.0.0\"\n",
        );

        // Equal version -> update_available = false
        let equal = run_update_script(
            &repo.join(".anvil/update.ps1"),
            &["-Action", "detect", "-RepositoryRoot", repo.to_str().unwrap()],
            &bin,
            &[("FAKE_LATEST", "2.0.0")],
        );
        assert!(equal.status.success(), "{}", String::from_utf8_lossy(&equal.stderr));
        let report: Value = serde_json::from_slice(&equal.stdout).unwrap();
        assert_eq!(report["registry"], "crates-io");
        assert_eq!(report["update_available"], false);

        // Downgrade -> fails closed
        let downgrade = run_update_script(
            &repo.join(".anvil/update.ps1"),
            &["-Action", "detect", "-RepositoryRoot", repo.to_str().unwrap()],
            &bin,
            &[("FAKE_LATEST", "1.9.9")],
        );
        assert!(!downgrade.status.success(), "downgrade must be rejected");
        assert!(String::from_utf8_lossy(&downgrade.stderr).contains("older than current"));

        // Conflicting manifest + legacy lock -> fails closed
        write_file(
            &repo.join(".anvil/manifest.toml"),
            "version = 2\ntool = \"anvil\"\ntool_version = \"2.0.0\"\n",
        );
        let conflict = run_update_script(
            &repo.join(".anvil/update.ps1"),
            &["-Action", "detect", "-RepositoryRoot", repo.to_str().unwrap()],
            &bin,
            &[("FAKE_LATEST", "2.1.0")],
        );
        assert!(!conflict.status.success(), "diverging manifests must be rejected");
        assert!(String::from_utf8_lossy(&conflict.stderr).contains("different ownership state"));
    }

    fn verify_single_commit_bundle(repo: &Path, bundle: &Path, bare: &Path, base_sha: &str, branch: &str) {
        assert!(bundle.is_file(), "update.bundle must be created");
        assert!(Command::new("git").args(["init", "--bare"]).arg(bare).status().unwrap().success());
        assert!(
            Command::new("git")
                .arg("--git-dir")
                .arg(bare)
                .args(["fetch", "--no-tags"])
                .arg(repo)
                .arg("refs/heads/main:refs/remotes/origin/main")
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .arg("--git-dir")
                .arg(bare)
                .args(["fetch", "--no-tags"])
                .arg(bundle)
                .arg(format!("refs/heads/{branch}:refs/heads/{branch}"))
                .status()
                .unwrap()
                .success()
        );
        let count = String::from_utf8(
            Command::new("git")
                .arg("--git-dir")
                .arg(bare)
                .args(["rev-list", "--count", &format!("{base_sha}..refs/heads/{branch}")])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert_eq!(count.trim(), "1");
        let parent = String::from_utf8(
            Command::new("git")
                .arg("--git-dir")
                .arg(bare)
                .args(["rev-parse", &format!("refs/heads/{branch}^")])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert_eq!(parent.trim(), base_sha);
    }

    #[test]
    #[cfg_attr(miri, ignore = "uses filesystem and subprocesses; miri isolation forbids them")]
    fn generate_produces_verified_single_commit_bundle_even_when_validation_fails() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let bin = tmp.path().join("bin");
        let out_dir = tmp.path().join("out");
        let bare = tmp.path().join("bare.git");
        let cargo_log = tmp.path().join("cargo.log");
        let just_log = tmp.path().join("just.log");
        install_fake_tools(&bin);

        write_file(&repo.join(".anvil/update.ps1"), UPDATE_SCRIPT);
        write_file(
            &repo.join(".anvil/manifest.toml"),
            "version = 2\ntool = \"demoforge\"\ntool_version = \"1.2.3\"\n",
        );
        write_file(&repo.join("generated.txt"), "old\n");
        let base_sha = init_git_repo(&repo);

        let out = run_update_script(
            &repo.join(".anvil/update.ps1"),
            &[
                "-Action",
                "generate",
                "-RepositoryRoot",
                repo.to_str().unwrap(),
                "-Tool",
                "demoforge",
                "-Package",
                "cargo-demoforge",
                "-TargetVersion",
                "1.4.0",
                "-Registry",
                "private-feed",
                "-ValidationRecipe",
                "anvil-pr-fast",
                "-OutputDir",
                out_dir.to_str().unwrap(),
            ],
            &bin,
            &[
                ("FAKE_CARGO_LOG", cargo_log.to_str().unwrap()),
                ("FAKE_JUST_LOG", just_log.to_str().unwrap()),
                ("FAKE_JUST_EXIT", "17"),
                ("FAKE_EMIT_PROPOSAL", "1"),
            ],
        );
        assert!(
            out.status.success(),
            "generate must succeed and record validation failure for draft PR:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );

        let result: Value = serde_json::from_str(&fs::read_to_string(out_dir.join("result.json")).unwrap()).unwrap();
        assert_eq!(result["tool"], "demoforge");
        assert_eq!(result["package"], "cargo-demoforge");
        assert_eq!(result["base_sha"], base_sha);
        assert_eq!(result["branch"], "anvil/update-cargo-demoforge-1.4.0");
        assert_eq!(result["pr_title"], "chore(anvil): update cargo-demoforge to 1.4.0");
        assert_eq!(result["has_changes"], true);
        assert_eq!(result["proposals"], serde_json::json!(["custom.yml.anvil-proposed"]));
        assert_eq!(result["validation_ran"], true);
        assert_eq!(result["validation_succeeded"], false);
        assert_eq!(result["validation_exit_code"], 17);

        let cargo_calls = fs::read_to_string(&cargo_log).unwrap();
        assert!(cargo_calls.contains("--locked"), "{cargo_calls}");
        assert!(
            cargo_calls.contains("--version =1.4.0 cargo-demoforge --registry private-feed"),
            "{cargo_calls}"
        );
        assert!(cargo_calls.lines().any(|line| line.trim() == "demoforge"), "{cargo_calls}");

        let just_calls = fs::read_to_string(&just_log).unwrap();
        assert!(just_calls.contains("anvil-pr-fast ANVIL_IMPACT=off"), "{just_calls}");

        verify_single_commit_bundle(
            &repo,
            &out_dir.join("update.bundle"),
            &bare,
            &base_sha,
            "anvil/update-cargo-demoforge-1.4.0",
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "uses filesystem and subprocesses; miri isolation forbids them")]
    fn generate_refuses_mismatched_owner_or_dirty_tree() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let bin = tmp.path().join("bin");
        let out_dir = tmp.path().join("out");
        install_fake_tools(&bin);
        write_file(&repo.join(".anvil/update.ps1"), UPDATE_SCRIPT);
        write_file(
            &repo.join(".anvil/manifest.toml"),
            "version = 2\ntool = \"demoforge\"\ntool_version = \"1.2.3\"\n",
        );
        init_git_repo(&repo);

        // Wrong tool owner
        let wrong_owner = run_update_script(
            &repo.join(".anvil/update.ps1"),
            &[
                "-Action",
                "generate",
                "-RepositoryRoot",
                repo.to_str().unwrap(),
                "-Tool",
                "anvil",
                "-TargetVersion",
                "2.0.0",
                "-OutputDir",
                out_dir.to_str().unwrap(),
            ],
            &bin,
            &[],
        );
        assert!(!wrong_owner.status.success());
        assert!(String::from_utf8_lossy(&wrong_owner.stderr).contains("does not match manifest owner"));

        // Dirty tree
        write_file(&repo.join("untracked.txt"), "dirty\n");
        let dirty = run_update_script(
            &repo.join(".anvil/update.ps1"),
            &[
                "-Action",
                "generate",
                "-RepositoryRoot",
                repo.to_str().unwrap(),
                "-Tool",
                "demoforge",
                "-TargetVersion",
                "2.0.0",
                "-OutputDir",
                out_dir.to_str().unwrap(),
            ],
            &bin,
            &[],
        );
        assert!(!dirty.status.success());
        assert!(String::from_utf8_lossy(&dirty.stderr).contains("must be clean"));
    }
}
