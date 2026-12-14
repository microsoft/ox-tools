// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::path::Path;
use std::process::Command;
use std::{env, io};

use ohno::{AppError, IntoAppError as _, app_err, bail};

use super::{Commands, Metadata};

pub(super) fn resolve(
    explicit: Option<&str>,
    env: impl Fn(&'static str) -> Result<String, env::VarError>,
    commands: &Commands<'_>,
) -> Result<String, AppError> {
    let value = |key| match env(key) {
        Ok(value) => Ok(Some(value).filter(|s| !s.is_empty())),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(app_err!("Reading {key}: {error}")),
    };
    if let Some(base) = explicit {
        return Ok(base.to_owned());
    }
    if let Some(base) = value("BASE_REF")? {
        return Ok(base);
    }
    if let Some(target) = value("SYSTEM_PULLREQUEST_TARGETBRANCH")? {
        return Ok(format!("origin/{}", target.strip_prefix("refs/heads/").unwrap_or(&target)));
    }
    if let Some(target) = value("GITHUB_BASE_REF")? {
        return Ok(format!("origin/{target}"));
    }
    let probe = (commands.0)(Command::new("git").args(["show-ref", "--verify", "--quiet", "refs/remotes/origin/main"]))?;
    match probe.status.code() {
        Some(0) => Ok("origin/main".to_owned()),
        Some(1) => Ok("origin/master".to_owned()),
        _ => Err(app_err!("Checking for origin/main: git show-ref exited with {}", probe.status)),
    }
}

pub(super) fn read(
    commands: &Commands<'_>,
    commit: &str,
    relative_root: &Path,
    toolchain: &str,
    parent: &Path,
    inspect: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<Option<Metadata>, AppError> {
    // Use the physical parent path so Git's registered worktree can be matched after a failed checkout.
    let scratch = dunce::canonicalize(parent)
        .and_then(|parent| {
            // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, reason = "The scratch prefix is diagnostic only; tempfile generates a unique directory regardless.")]
            tempfile::Builder::new().prefix("ark-release-").tempdir_in(parent)
        })
        .into_app_err_with(|| format!("Preparing baseline scratch in {}", parent.display()))?;
    let result = read_tree(
        commands,
        commit,
        relative_root,
        toolchain,
        // #[gamma::skip(literal.str_to_xyzzy, reason = "The worktree is a private child of fresh scratch, used consistently for checkout and cleanup.")]
        &scratch.path().join("baseline"),
        inspect,
    );
    finish(result, scratch.close().map_err(AppError::from))
}

fn read_tree(
    commands: &Commands<'_>,
    commit: &str,
    relative_root: &Path,
    toolchain: &str,
    tree: &Path,
    inspect: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<Option<Metadata>, AppError> {
    let mut add = Command::new("git");
    add.env("GIT_LFS_SKIP_SMUDGE", "1")
        .args(["worktree", "add", "--quiet", "--detach"])
        .arg(tree)
        .arg(commit);
    let added = commands.output(&mut add, &format!("Checking out baseline {commit} at {}", tree.display()));
    let directory = tree.join(relative_root);
    let manifest = directory.join("Cargo.toml");
    let needs_probe = added.is_err();
    let result = added.and_then(|_| {
        baseline_metadata(&manifest, inspect(&manifest), || {
            commands.metadata(toolchain, &directory, Some(Path::new("Cargo.toml")))
        })
    });
    finish(result, remove(commands, tree, needs_probe))
}

fn baseline_metadata(
    manifest: &Path,
    exists: io::Result<()>,
    read: impl FnOnce() -> Result<Metadata, AppError>,
) -> Result<Option<Metadata>, AppError> {
    match exists {
        Ok(()) => read().map(Some),
        Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => Ok(None),
        Err(error) => Err(error).into_app_err_with(|| format!("Inspecting baseline manifest {}", manifest.display())),
    }
}

fn remove(commands: &Commands<'_>, tree: &Path, needs_probe: bool) -> Result<(), AppError> {
    if needs_probe {
        // A failed checkout may already have registered (and locked) the worktree.
        let list = commands.output(
            Command::new("git").args(["worktree", "list", "--porcelain", "-z"]),
            "Listing Git worktrees",
        )?;
        let entry = format!("worktree {}", tree.display()).replace(std::path::MAIN_SEPARATOR, "/");
        if !list.split(|&b| b == 0).any(|field| field == entry.as_bytes()) {
            return Ok(());
        }
    }
    commands.output(
        Command::new("git").args(["worktree", "remove", "--force", "--force"]).arg(tree),
        &format!("Removing baseline worktree {}", tree.display()),
    )?;
    Ok(())
}

fn finish<T>(result: Result<T, AppError>, cleanup: Result<(), AppError>) -> Result<T, AppError> {
    match (result, cleanup) {
        (Err(primary), Err(cleanup)) => bail!("{primary}; cleanup also failed: {cleanup}"),
        (Err(error), _) | (_, Err(error)) => Err(error),
        (Ok(value), Ok(())) => Ok(value),
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{assert_command, assert_error_operation, response};
    use super::*;

    #[test]
    fn baseline_overrides_do_not_probe_default_branches() {
        let inputs = [
            ("BASE_REF", "HEAD^"),
            ("SYSTEM_PULLREQUEST_TARGETBRANCH", "refs/heads/next"),
            ("GITHUB_BASE_REF", "dev"),
        ];
        for (explicit, start, expected) in [
            (Some("tag"), 0, "tag"),
            (None, 0, "HEAD^"),
            (None, 1, "origin/next"),
            (None, 2, "origin/dev"),
        ] {
            let env = |key: &str| {
                inputs[start..]
                    .iter()
                    .find(|(k, _)| k == &key)
                    .map(|(_, v)| (*v).to_owned())
                    .ok_or(env::VarError::NotPresent)
            };
            assert_eq!(
                resolve(explicit, env, &Commands(&|_| panic!("unexpected ref probe"), None)).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn only_a_missing_main_selects_master() {
        for (code, expected) in [(0, "origin/main"), (1, "origin/master")] {
            let probe = |cmd: &mut Command| {
                assert_command(cmd, "git", &["show-ref", "--verify", "--quiet", "refs/remotes/origin/main"]);
                Ok(response(code, b"", b""))
            };
            assert_eq!(resolve(None, |_| Ok(String::new()), &Commands(&probe, None)).unwrap(), expected);
        }
        let failed = response(2, b"", b"");
        let expected = format!("Checking for origin/main: git show-ref exited with {}", failed.status);
        let error = resolve(None, |_| Err(env::VarError::NotPresent), &Commands(&|_| Ok(failed.clone()), None)).unwrap_err();
        assert_eq!(error.message(), expected);
        for invalid in ["BASE_REF", "SYSTEM_PULLREQUEST_TARGETBRANCH", "GITHUB_BASE_REF"] {
            let error = super::super::discover(
                &super::super::Args { base: None, output: None },
                &Commands(&|_| panic!("unexpected ref probe"), None),
                |key| {
                    if key == invalid {
                        Err(env::VarError::NotUnicode("invalid".into()))
                    } else {
                        Err(env::VarError::NotPresent)
                    }
                },
                Path::new("unused"),
                |_| panic!("unexpected checkout"),
                Vec::new(),
            )
            .unwrap_err();
            assert_eq!(
                error.message(),
                format!("Reading {invalid}: {}", env::VarError::NotUnicode("invalid".into()))
            );
        }
        let error = resolve(
            None,
            |_| Err(env::VarError::NotPresent),
            &Commands(&|_| Err(io::Error::other("git unavailable")), None),
        )
        .unwrap_err();
        assert_eq!(error.downcast_ref::<io::Error>().unwrap().to_string(), "git unavailable");
    }

    #[test]
    fn only_a_missing_baseline_manifest_means_a_new_workspace() {
        let manifest = Path::new("workspace/Cargo.toml");
        for kind in [io::ErrorKind::NotFound, io::ErrorKind::NotADirectory] {
            let missing = baseline_metadata(manifest, Err(kind.into()), || panic!("read an absent manifest")).unwrap();
            assert!(missing.is_none(), "{kind}");
        }
        let error = baseline_metadata(manifest, Err(io::ErrorKind::PermissionDenied.into()), || {
            panic!("read an inaccessible manifest")
        })
        .err()
        .unwrap();
        assert_error_operation(&error, "Inspecting baseline manifest workspace/Cargo.toml");
        assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::PermissionDenied);
        let error = baseline_metadata(manifest, Ok(()), || Err(app_err!("invalid manifest")))
            .err()
            .unwrap();
        assert_eq!(error.message(), "invalid manifest");
    }

    #[test]
    fn failed_checkout_only_removes_its_own_registered_worktree() {
        let tree = Path::new("tmp").join("work tree");
        for registered in [true, false] {
            let step = std::cell::Cell::new(0);
            let checkout = response(128, b"", b"checkout failed\n");
            let cleanup = response(2, b"", b"locked\n");
            let runner = |cmd: &mut Command| {
                let i = step.replace(step.get() + 1);
                Ok(match i {
                    0 => {
                        assert_command(
                            cmd,
                            "git",
                            &["worktree", "add", "--quiet", "--detach", tree.to_str().unwrap(), "sha"],
                        );
                        checkout.clone()
                    }
                    1 => {
                        assert_command(cmd, "git", &["worktree", "list", "--porcelain", "-z"]);
                        let list = if registered {
                            "worktree elsewhere\0\0worktree tmp/work tree\0locked\0"
                        } else {
                            "worktree tmp/work tree-other\0"
                        };
                        response(0, list.as_bytes(), b"")
                    }
                    2 if registered => {
                        assert_command(cmd, "git", &["worktree", "remove", "--force", "--force", tree.to_str().unwrap()]);
                        cleanup.clone()
                    }
                    _ => panic!("unexpected Git operation {cmd:?}"),
                })
            };
            let error = read_tree(&Commands(&runner, None), "sha", Path::new("ws"), "rust", &tree, |_| {
                panic!("cannot read a failed checkout")
            })
            .err()
            .unwrap();
            let primary = format!(
                "Checking out baseline sha at {}: {}: checkout failed",
                tree.display(),
                checkout.status
            );
            if registered {
                assert_eq!(step.get(), 3);
                let secondary = format!("Removing baseline worktree {}: {}: locked", tree.display(), cleanup.status);
                // AppError's Display includes source location when available.
                let diagnostic = error.to_string();
                assert!(diagnostic.find(&primary).unwrap() < diagnostic.find(&secondary).unwrap());
            } else {
                assert_eq!(step.get(), 2);
                assert_eq!(error.message(), primary);
            }
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "verifies scratch path normalization on the host filesystem")]
    fn failed_checkout_finds_registration_with_a_non_normalized_scratch_parent() {
        let parent = tempfile::tempdir().unwrap();
        let child = tempfile::tempdir_in(parent.path()).unwrap();
        let non_normalized = child.path().join("..");
        let expected_parent = dunce::canonicalize(parent.path()).unwrap();
        let step = std::cell::Cell::new(0);
        let tree = std::cell::RefCell::new(std::path::PathBuf::new());
        let checkout = response(128, b"", b"checkout failed\n");
        let runner = |cmd: &mut Command| {
            Ok(match step.replace(step.get() + 1) {
                0 => {
                    let path = Path::new(cmd.get_args().nth(4).unwrap());
                    assert_command(
                        cmd,
                        "git",
                        &["worktree", "add", "--quiet", "--detach", path.to_str().unwrap(), "sha"],
                    );
                    assert_eq!(path.parent().unwrap().parent().unwrap(), expected_parent);
                    tree.replace(path.to_owned());
                    checkout.clone()
                }
                1 => {
                    assert_command(cmd, "git", &["worktree", "list", "--porcelain", "-z"]);
                    let git_path = tree.borrow().to_str().unwrap().replace(std::path::MAIN_SEPARATOR, "/");
                    response(0, format!("worktree {git_path}\0locked\0\0").as_bytes(), b"")
                }
                2 => {
                    assert_command(
                        cmd,
                        "git",
                        &["worktree", "remove", "--force", "--force", tree.borrow().to_str().unwrap()],
                    );
                    response(0, b"", b"")
                }
                _ => panic!("unexpected Git operation {cmd:?}"),
            })
        };
        let error = read(&Commands(&runner, None), "sha", Path::new("ws"), "rust", &non_normalized, |_| {
            panic!("cannot read a failed checkout")
        })
        .err()
        .unwrap();
        assert_eq!(step.get(), 3);
        assert_eq!(
            error.message(),
            format!(
                "Checking out baseline sha at {}: {}: checkout failed",
                tree.borrow().display(),
                checkout.status
            )
        );
        assert!(!tree.borrow().parent().unwrap().exists());
    }

    #[test]
    fn a_failed_worktree_listing_does_not_attempt_removal() {
        let error = remove(
            &Commands(
                &|cmd| {
                    assert_command(cmd, "git", &["worktree", "list", "--porcelain", "-z"]);
                    Err(io::Error::other("listing unavailable"))
                },
                None,
            ),
            Path::new("tree"),
            true,
        )
        .unwrap_err();
        assert_error_operation(&error, "Listing Git worktrees");
        let cause = error.downcast_ref::<io::Error>().unwrap();
        assert_eq!(cause.kind(), io::ErrorKind::Other);
        assert_eq!(cause.to_string(), "listing unavailable");
    }
}
