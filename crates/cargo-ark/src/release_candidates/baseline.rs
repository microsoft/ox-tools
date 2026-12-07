// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::path::Path;
use std::process::Command;
use std::{env, fs, io};

use ohno::{AppError, app_err, bail};

use super::{Metadata, metadata, output};

pub(super) fn resolve(explicit: Option<&str>) -> Result<String, AppError> {
    choose_base(
        explicit,
        |key| match env::var(key) {
            Ok(value) => Ok(Some(value).filter(|s| !s.is_empty())),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(error) => Err(app_err!("Reading {key}: {error}")),
        },
        || {
            let status = Command::new("git")
                .args(["show-ref", "--verify", "--quiet", "refs/remotes/origin/main"])
                .status()?;
            match status.code() {
                Some(0) => Ok(true),
                Some(1) => Ok(false),
                _ => Err(app_err!("Checking for origin/main: git show-ref exited with {status}")),
            }
        },
    )
}

fn choose_base(
    explicit: Option<&str>,
    env: impl Fn(&str) -> Result<Option<String>, AppError>,
    has_main: impl FnOnce() -> Result<bool, AppError>,
) -> Result<String, AppError> {
    if let Some(base) = explicit {
        return Ok(base.to_owned());
    }
    if let Some(base) = env("BASE_REF")? {
        return Ok(base);
    }
    if let Some(target) = env("SYSTEM_PULLREQUEST_TARGETBRANCH")? {
        return Ok(format!("origin/{}", target.strip_prefix("refs/heads/").unwrap_or(&target)));
    }
    if let Some(target) = env("GITHUB_BASE_REF")? {
        return Ok(format!("origin/{target}"));
    }
    Ok(if has_main()? { "origin/main" } else { "origin/master" }.to_owned())
}

pub(super) fn read(commit: &str, relative_root: &Path, toolchain: &str) -> Result<Option<Metadata>, AppError> {
    let parent = crate::ci_temp_dir().unwrap_or_else(env::temp_dir);
    let scratch = tempfile::Builder::new()
        .prefix("ark-release-")
        .tempdir_in(&parent)
        .map_err(|error| app_err!("Preparing baseline scratch in {}: {error}", parent.display()))?;
    let tree = scratch.path().join("baseline");
    let mut add = Command::new("git");
    add.env("GIT_LFS_SKIP_SMUDGE", "1")
        .args(["worktree", "add", "--quiet", "--detach"])
        .arg(&tree)
        .arg(commit);
    let added = output(&mut add, &format!("Checking out baseline {commit} at {}", tree.display()));
    let directory = tree.join(relative_root);
    let manifest = directory.join("Cargo.toml");
    let result = with_checkout(
        added.map(|_| ()),
        || {
            baseline_metadata(&manifest, fs::symlink_metadata(&manifest).map(|_| ()), || {
                metadata(toolchain, &directory, Some(Path::new("Cargo.toml")))
            })
        },
        |needs_probe| remove(&tree, needs_probe),
    );
    finish(result, scratch.close().map_err(AppError::from))
}

fn baseline_metadata(
    manifest: &Path,
    exists: io::Result<()>,
    read: impl FnOnce() -> Result<Metadata, AppError>,
) -> Result<Option<Metadata>, AppError> {
    match exists {
        Ok(()) => read().map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(app_err!("Inspecting baseline manifest {}: {error}", manifest.display())),
    }
}

fn with_checkout<T>(
    added: Result<(), AppError>,
    read: impl FnOnce() -> Result<T, AppError>,
    remove: impl FnOnce(bool) -> Result<(), AppError>,
) -> Result<T, AppError> {
    let needs_probe = added.is_err();
    finish(added.and_then(|()| read()), remove(needs_probe))
}

fn remove(tree: &Path, needs_probe: bool) -> Result<(), AppError> {
    if needs_probe {
        // A failed checkout may already have registered (and locked) the worktree.
        let list = output(
            Command::new("git").args(["worktree", "list", "--porcelain", "-z"]),
            "Listing Git worktrees",
        )?;
        let entry = format!("worktree {}", tree.display()).replace(std::path::MAIN_SEPARATOR, "/");
        if !list.split(|&b| b == 0).any(|field| field == entry.as_bytes()) {
            return Ok(());
        }
    }
    output(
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
            let env = |key: &str| Ok(inputs[start..].iter().find(|(k, _)| k == &key).map(|(_, v)| (*v).to_owned()));
            assert_eq!(choose_base(explicit, env, || panic!("unexpected ref probe")).unwrap(), expected);
        }
    }

    #[test]
    fn only_a_missing_main_selects_master() {
        for (found, expected) in [(true, "origin/main"), (false, "origin/master")] {
            assert_eq!(choose_base(None, |_| Ok(None), || Ok(found)).unwrap(), expected);
        }
        let error = choose_base(None, |_| Ok(None), || Err(app_err!("probe failed"))).unwrap_err();
        assert!(error.to_string().contains("probe failed"));
    }

    #[test]
    fn only_a_missing_baseline_manifest_means_a_new_workspace() {
        let manifest = Path::new("workspace/Cargo.toml");
        let missing = baseline_metadata(manifest, Err(io::ErrorKind::NotFound.into()), || panic!("read an absent manifest")).unwrap();
        assert!(missing.is_none());
        let error = baseline_metadata(manifest, Err(io::ErrorKind::PermissionDenied.into()), || {
            panic!("read an inaccessible manifest")
        })
        .err()
        .unwrap();
        assert!(error.to_string().contains("Inspecting baseline manifest workspace/Cargo.toml"));
        let error = baseline_metadata(manifest, Ok(()), || Err(app_err!("invalid manifest")))
            .err()
            .unwrap();
        assert!(error.to_string().contains("invalid manifest"));
    }

    #[test]
    fn checkout_failure_probes_for_partial_registration_before_returning() {
        let mut probed = false;
        let error = with_checkout::<()>(
            Err(app_err!("checkout failed")),
            || panic!("read failed checkout"),
            |probe| {
                probed = probe;
                Ok(())
            },
        )
        .unwrap_err();
        assert!(probed);
        assert!(error.to_string().contains("checkout failed"));
    }

    #[test]
    fn cleanup_failure_never_masks_discovery_failure_or_permits_success() {
        let remove = |probe: bool| {
            assert!(!probe, "successful checkout is always registered");
            Err(app_err!("remove failed"))
        };
        let error = with_checkout(Ok(()), || Ok(42), remove).unwrap_err();
        assert!(error.to_string().contains("remove failed"));
        let error = with_checkout::<()>(Ok(()), || Err(app_err!("metadata failed")), remove).unwrap_err();
        let diagnostic = error.to_string();
        assert!(diagnostic.find("metadata failed").unwrap() < diagnostic.find("remove failed").unwrap());
    }
}
