// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::process::ExitStatus;

use serde_json::{Value, json};

use super::*;

#[test]
fn classifies_version_precedence_not_api_compatibility() {
    use Classification::{Breaking, Compatible};
    for (old, new, expected) in [
        ("1.2.3", "2.0.0", Some(Breaking)),
        ("1.2.3", "1.3.0", Some(Compatible)),
        ("1.2.3", "1.2.4", Some(Compatible)),
        ("0.1.9", "0.2.0", Some(Breaking)),
        ("0.1.9", "0.1.10", Some(Compatible)),
        ("0.0.9", "0.0.10", Some(Breaking)),
        ("1.0.0-rc.2", "1.0.0-rc.10", Some(Breaking)),
        ("1.0.0-rc.2", "1.0.0", Some(Breaking)),
        ("1.0.0", "1.0.0-alpha", Some(Breaking)),
        ("2.0.0-rc.2", "1.0.0", Some(Breaking)),
        ("1.0.0-rc.10", "1.0.0-rc.2", Some(Breaking)),
        ("1.0.0-rc.2+old", "1.0.0-rc.2+new", None),
        ("1.0.0+build", "1.0.0", None),
    ] {
        assert_eq!(
            classify("peer", Some(&old.parse().unwrap()), &new.parse().unwrap(), "base").unwrap(),
            expected,
            "{old} -> {new}"
        );
    }
    let error = classify("peer", Some(&"1.0.10".parse().unwrap()), &"1.0.9".parse().unwrap(), "HEAD^").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Package 'peer' decreases from 1.0.10 to 1.0.9 against baseline 'HEAD^'")
    );
}

fn package(name: &str, version: &str, path: &str, publish: Option<&[&str]>) -> Value {
    json!({"id": format!("{path}#{name}@{version}"), "name": name, "manifest_path": path, "version": version, "publish": publish})
}

fn workspace(packages: &[Value]) -> Metadata {
    serde_json::from_value(json!({
        "workspace_root": "repo/ws",
        "packages": packages,
        "workspace_members": packages.iter().filter(|p| p["name"] != "dependency").map(|p| &p["id"]).collect::<Vec<_>>(),
    }))
    .unwrap()
}

#[test]
fn selects_publishable_members_by_name_and_preserves_complete_report_fields() {
    let baseline = workspace(&[
        package("one", "1.0.0+old", "repo/ws/before/Cargo.toml", None),
        package("enabled", "1.0.0", "repo/ws/enabled/Cargo.toml", Some(&[])),
        package("removed", "1.0.0", "repo/ws/gone/Cargo.toml", None),
    ]);
    let current = workspace(&[
        package("one", "1.0.1+new", "repo/ws/after/Cargo.toml", Some(&["company"])),
        package("enabled", "1.0.0", "repo/ws/enabled/Cargo.toml", None),
        package("new", "0.1.0", "repo/new/Cargo.toml", None),
        package("private", "2.0.0", "repo/ws/private/Cargo.toml", Some(&[])),
        package("dependency", "1.0.0", "repo/ws/dep/Cargo.toml", None),
    ]);
    let report = serde_json::to_value(select(&current, Some(&baseline), "main").unwrap()).unwrap();
    let candidates = report.as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    assert!(candidates.contains(&json!({
        "name":"one","manifest_path":"after/Cargo.toml","old_version":"1.0.0+old","new_version":"1.0.1+new","classification":"compatible"
    })));
    assert!(candidates.contains(&json!({
        "name":"new","manifest_path":"../new/Cargo.toml","old_version":null,"new_version":"0.1.0","classification":"new"
    })));
    assert!(select(&current, Some(&current), "HEAD").unwrap().is_empty());
    let initial = select(&current, None, "before-workspace").unwrap();
    assert_eq!(initial.len(), 3);
    assert!(
        initial
            .iter()
            .all(|c| c.classification == Classification::New && c.old_version.is_none())
    );
}

#[test]
#[cfg_attr(miri, ignore = "tests report file replacement on the host filesystem")]
fn empty_report_replaces_previous_output_in_a_new_directory() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("target").join("candidates.json");
    write_report(&path, |out| out.write_all(b"[{\"name\":\"previous\"}]")).unwrap();
    let error = write_report(&path, |out| {
        out.write_all(b"[")?;
        Err(io::Error::other("report interrupted"))
    })
    .unwrap_err();
    assert_error_operation(&error, &format!("Writing candidate report {}", path.display()));
    assert_eq!(error.downcast_ref::<io::Error>().unwrap().to_string(), "report interrupted");
    assert_eq!(fs::read(&path).unwrap(), b"[{\"name\":\"previous\"}]");
    write_report(&path, |out| out.write_all(b"[]\n")).unwrap();
    assert_eq!(fs::read(path).unwrap(), b"[]\n");
}

#[test]
fn a_bare_report_filename_is_staged_in_the_current_directory() {
    assert_eq!(report_parent(Path::new("candidates.json")), Path::new("."));
}

pub(super) fn response(code: u8, stdout: &[u8], stderr: &[u8]) -> Output {
    #[cfg(unix)]
    let status = <ExitStatus as std::os::unix::process::ExitStatusExt>::from_raw(i32::from(code) << 8);
    #[cfg(windows)]
    let status = <ExitStatus as std::os::windows::process::ExitStatusExt>::from_raw(u32::from(code));
    Output {
        status,
        stdout: stdout.into(),
        stderr: stderr.into(),
    }
}

pub(super) fn assert_command(command: &Command, program: &str, args: &[&str]) {
    assert_eq!(command.get_program(), OsStr::new(program));
    assert!(
        command.get_args().eq(args.iter().map(OsStr::new)),
        "{command:?} should take {args:?}"
    );
}

pub(super) fn assert_error_operation(error: &AppError, expected: &str) {
    let diagnostic = error.to_string();
    let context = diagnostic.lines().nth(1).expect("the I/O error carries its operation as context");
    let (context, _) = context.rsplit_once(" (at ").expect("ohno appends the source location");
    assert_eq!(context, format!("> {expected}"));
}

fn checkout_command(
    cmd: &Command,
    i: usize,
    tree: &RefCell<PathBuf>,
    scratch_parent: &Path,
    cleanup_fails: bool,
    home: Option<&Path>,
) -> Output {
    let text = match i {
        0 => {
            assert_command(cmd, "git", &["rev-parse", "--verify", "--end-of-options", "release^{commit}"]);
            "commit-id\r\n".into()
        }
        1 => {
            assert_command(cmd, "git", &["rev-parse", "--show-toplevel"]);
            "checkout\n".into()
        }
        2 => {
            assert_command(cmd, "rustc", &["--print", "sysroot"]);
            "selected toolchain\r\n".into()
        }
        3 | 5 => {
            let mut args = vec!["metadata", "--no-deps", "--format-version", "1", "--locked"];
            let (directory, version) = if i == 3 {
                (PathBuf::from("."), "1.1.0")
            } else {
                args.extend(["--manifest-path", "Cargo.toml"]);
                (tree.borrow().join("nested"), "1.0.0")
            };
            assert_command(cmd, "cargo", &args);
            assert_eq!(cmd.get_current_dir(), Some(directory.as_path()));
            let expected = home
                .map(|path| (OsStr::new("CARGO_HOME"), Some(path.as_os_str())))
                .into_iter()
                .chain([(OsStr::new("RUSTUP_TOOLCHAIN"), Some(OsStr::new("selected toolchain")))]);
            assert!(cmd.get_envs().eq(expected), "unexpected metadata environment: {cmd:?}");
            let manifest = Path::new("checkout").join("nested").join("crate").join("Cargo.toml");
            let p = package("demo", version, manifest.to_str().unwrap(), None);
            json!({"workspace_root":"checkout/nested", "packages":[p], "workspace_members":[p["id"]]}).to_string()
        }
        4 => {
            let args: Vec<_> = cmd.get_args().collect();
            let path = Path::new(args[4]);
            assert!(path.starts_with(dunce::canonicalize(scratch_parent).unwrap()));
            assert_command(
                cmd,
                "git",
                &["worktree", "add", "--quiet", "--detach", path.to_str().unwrap(), "commit-id"],
            );
            assert_eq!(
                cmd.get_envs().collect::<Vec<_>>(),
                [(OsStr::new("GIT_LFS_SKIP_SMUDGE"), Some(OsStr::new("1")))]
            );
            tree.replace(path.to_owned());
            String::new()
        }
        6 => {
            assert_command(
                cmd,
                "git",
                &["worktree", "remove", "--force", "--force", tree.borrow().to_str().unwrap()],
            );
            if cleanup_fails {
                return response(2, b"", b"remove failed\n");
            }
            String::new()
        }
        _ => panic!("unexpected command after cleanup: {cmd:?}"),
    };
    response(0, text.as_bytes(), b"")
}

#[test]
#[cfg_attr(miri, ignore = "verifies scratch and report file lifecycle on the host filesystem")]
fn discovers_against_pinned_commit_then_emits_only_after_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    let report = temp.path().join("reports").join("candidates.json");
    let invocation = temp.path().join("invocation");
    let absolute_home = invocation.join(".cargo-home");
    for (to_file, cleanup_fails, inherited, expected_home) in [
        (false, false, PathBuf::from(".cargo-home"), Some(absolute_home.as_path())),
        (true, false, absolute_home.clone(), Some(absolute_home.as_path())),
        (true, true, PathBuf::new(), None),
    ] {
        let step = Cell::new(0);
        let tree = RefCell::new(PathBuf::new());
        let home = cargo_home(Some(inherited), |relative| {
            assert_eq!(relative, Path::new(".cargo-home"));
            Ok(invocation.join(relative))
        })
        .unwrap();
        let runner = |cmd: &mut Command| {
            Ok(checkout_command(
                cmd,
                step.replace(step.get() + 1),
                &tree,
                temp.path(),
                cleanup_fails,
                expected_home,
            ))
        };
        let path = if cleanup_fails {
            temp.path().join("failed.json")
        } else {
            report.clone()
        };
        let args = Args {
            base: None,
            output: to_file.then(|| path.clone()),
        };
        let mut stdout = Vec::new();
        let result = discover(
            &args,
            &Commands(&runner, home),
            |k| {
                assert_eq!(k, "BASE_REF");
                Ok("release".into())
            },
            temp.path(),
            |manifest| {
                assert_eq!(manifest, tree.borrow().join("nested").join("Cargo.toml"));
                Ok(())
            },
            &mut stdout,
        );
        assert_eq!(step.get(), 7);
        assert!(!tree.borrow().parent().unwrap().exists());
        if cleanup_fails {
            let error = result.unwrap_err();
            assert_eq!(
                error.message(),
                format!(
                    "Removing baseline worktree {}: {}: remove failed",
                    tree.borrow().display(),
                    response(2, b"", b"").status
                )
            );
            assert!(!path.exists());
            assert_eq!(stdout, b"");
        } else {
            result.unwrap();
            let bytes = if to_file {
                assert_eq!(stdout, b"");
                fs::read(&path).unwrap()
            } else {
                assert!(!path.exists());
                stdout
            };
            let expected = json!([{"name":"demo","old_version":"1.0.0","new_version":"1.1.0","manifest_path":"crate/Cargo.toml","classification":"compatible"}]);
            assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), expected);
            assert_eq!(bytes.last(), Some(&b'\n'));
        }
    }
}

#[test]
fn unset_cargo_home_is_inherited_and_resolution_errors_are_reported() {
    assert_eq!(cargo_home(None, |_| panic!("unset CARGO_HOME must not be resolved")).unwrap(), None);
    let error = cargo_home(Some(".cargo-home".into()), |_| Err(io::ErrorKind::PermissionDenied.into())).unwrap_err();
    assert_error_operation(&error, "Resolving CARGO_HOME from the invocation directory");
    assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::PermissionDenied);
}

#[test]
fn failed_git_launch_reports_the_operation_before_producing_output() {
    let error = discover(
        &Args {
            base: Some("missing".into()),
            output: None,
        },
        &Commands(
            &|cmd| {
                assert_command(cmd, "git", &["rev-parse", "--verify", "--end-of-options", "missing^{commit}"]);
                Err(io::Error::other("git unavailable"))
            },
            None,
        ),
        |_| panic!("explicit baseline must win"),
        Path::new("unused"),
        |_| panic!("unexpected manifest"),
        Vec::new(),
    )
    .unwrap_err();
    assert_error_operation(&error, "Resolving baseline 'missing' (fetch its history or specify --base)");
    let cause = error.downcast_ref::<io::Error>().unwrap();
    assert_eq!(cause.kind(), io::ErrorKind::Other);
    assert_eq!(cause.to_string(), "git unavailable");
}

#[test]
fn workspace_outside_checkout_is_rejected_before_baseline_checkout() {
    let outputs = [
        "commit",
        "repository",
        "toolchain",
        r#"{"workspace_root":"elsewhere","packages":[],"workspace_members":[]}"#,
    ];
    let replies = RefCell::new(outputs.into_iter());
    let error = discover(
        &Args {
            base: Some("HEAD".into()),
            output: None,
        },
        &Commands(&|_| Ok(response(0, replies.borrow_mut().next().unwrap().as_bytes(), b"")), None),
        |_| panic!("unexpected env"),
        Path::new("unused"),
        |_| panic!("unexpected manifest"),
        Vec::new(),
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Workspace elsewhere must be inside Git checkout repository")
    );
}

#[test]
fn refuses_a_manifest_without_a_common_root() {
    let mut current = workspace(&[package("bad", "1.0.0", "relative/Cargo.toml", None)]);
    current.workspace_root = "/workspace".into();
    let error = select(&current, None, "release").err().unwrap();
    assert_eq!(
        error.message(),
        "Cannot express manifest relative/Cargo.toml relative to /workspace"
    );
}

enum Fault {
    GitRoot,
    Rustc,
    NonUtf8,
    Cargo,
    InvalidJson,
    Downgrade,
    Scratch,
    ReportParent,
    Persist,
    Stdout,
}

#[test]
#[cfg_attr(miri, ignore = "verifies report and scratch errors on the host filesystem")]
fn discovery_errors_propagate_without_replacing_the_report() {
    use Fault::{Cargo, Downgrade, GitRoot, InvalidJson, NonUtf8, Persist, ReportParent, Rustc, Scratch, Stdout};
    let temp = tempfile::tempdir().unwrap();
    let reports = temp.path().join("reports");
    let previous = reports.join("previous.json");
    write_report(&previous, |out| out.write_all(b"[]")).unwrap();
    for fault in [
        GitRoot,
        Rustc,
        NonUtf8,
        Cargo,
        InvalidJson,
        Downgrade,
        Scratch,
        ReportParent,
        Persist,
        Stdout,
    ] {
        let step = Cell::new(0);
        let tree = RefCell::new(PathBuf::new());
        let runner = |cmd: &mut Command| {
            let i = step.replace(step.get() + 1);
            let mut reply = checkout_command(cmd, i, &tree, temp.path(), false, None);
            match (&fault, i) {
                (GitRoot, 1) | (Rustc, 2) | (Cargo, 3) => return Err(io::Error::other("command unavailable")),
                (NonUtf8, 0) => reply.stdout = vec![0xff],
                (InvalidJson, 3) => reply.stdout = b"{".into(),
                (Downgrade, 3) => reply.stdout = String::from_utf8(reply.stdout).unwrap().replace("1.1.0", "0.9.0").into_bytes(),
                _ => {}
            }
            Ok(reply)
        };
        let args = Args {
            base: Some("release".into()),
            output: match fault {
                ReportParent => Some(previous.join("report.json")),
                Persist => Some(reports.clone()),
                Stdout => None,
                _ => Some(previous.clone()),
            },
        };
        let parent = if matches!(fault, Scratch) { &previous } else { temp.path() };
        let error = discover(
            &args,
            &Commands(&runner, None),
            |_| panic!("explicit baseline wins"),
            parent,
            |_| Ok(()),
            &mut [0u8; 0][..],
        )
        .unwrap_err();
        fault.assert_diagnostic(&error, &previous, &reports);
        assert_eq!(fs::read(&previous).unwrap(), b"[]");
    }
}

impl Fault {
    fn assert_diagnostic(&self, error: &AppError, previous: &Path, reports: &Path) {
        use Fault::{Cargo, Downgrade, GitRoot, InvalidJson, NonUtf8, Persist, ReportParent, Rustc, Scratch, Stdout};
        let io_cause = || error.downcast_ref::<io::Error>().unwrap();
        match self {
            GitRoot | Rustc | Cargo => {
                let expected = match self {
                    GitRoot => "Locating Git checkout",
                    Rustc => "Locating current Rust toolchain",
                    _ => "Reading Cargo metadata in .",
                };
                assert_error_operation(error, expected);
                assert_eq!(io_cause().kind(), io::ErrorKind::Other);
                assert_eq!(io_cause().to_string(), "command unavailable");
            }
            NonUtf8 => {
                let cause = error.downcast_ref::<std::string::FromUtf8Error>().unwrap();
                assert_eq!(cause.as_bytes(), [0xff]);
                assert_eq!(cause.utf8_error().valid_up_to(), 0);
                assert_eq!(cause.utf8_error().error_len(), Some(1));
            }
            InvalidJson => {
                let cause = error.downcast_ref::<serde_json::Error>().unwrap();
                assert_eq!(cause.classify(), serde_json::error::Category::Eof);
                assert_eq!((cause.line(), cause.column()), (1, 1));
            }
            Downgrade => assert_eq!(
                error.message(),
                "Package 'demo' decreases from 1.0.0 to 0.9.0 against baseline 'release'. Increase the version or choose the intended --base."
            ),
            Scratch => {
                assert_error_operation(error, &format!("Preparing baseline scratch in {}", previous.display()));
                let kind = io_cause().kind();
                assert!(matches!(kind, io::ErrorKind::NotFound | io::ErrorKind::NotADirectory), "{error}");
            }
            ReportParent => {
                assert_error_operation(
                    error,
                    &format!("Staging candidate report {}", previous.join("report.json").display()),
                );
                assert_eq!(io_cause().kind(), io::ErrorKind::AlreadyExists);
            }
            Persist => {
                assert_error_operation(error, &format!("Replacing candidate report {}", reports.display()));
                let kind = io_cause().kind();
                assert!(
                    matches!(kind, io::ErrorKind::PermissionDenied | io::ErrorKind::IsADirectory),
                    "{error}"
                );
            }
            Stdout => {
                assert_eq!(io_cause().kind(), io::ErrorKind::WriteZero);
                assert_eq!(io_cause().to_string(), "failed to write whole buffer");
            }
        }
    }
}
