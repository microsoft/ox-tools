// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

#[test]
fn compiler_version_evidence_requires_a_hash_release_and_host() {
    let fields = "\nrelease: 1.99.0-nightly\nhost: x86_64-pc-windows-msvc\n";
    for (version, hash) in [
        ("rustc 1.99.0-nightly (fixture)\ncommit-hash: abcdef0123", "abcdef0123"),
        ("rustc 1.99.0-nightly (fixture-ms-1.0+abcdef0123)", "ms-1.0+abcdef0123"),
    ] {
        let (tool, host) = read_tool_version(format!("{version}{fields}").as_bytes()).unwrap();
        assert_eq!(tool.commit, hash);
        assert_eq!(tool.release, "1.99.0-nightly");
        assert_eq!(host, "x86_64-pc-windows-msvc");
    }
    for (version, missing) in [
        ("rustc nightly (fixture-ms-1.0+bad)\nrelease: nightly\nhost: fixture", "commit-hash"),
        ("rustc nightly\ncommit-hash: 123456789\nhost: fixture", "release"),
        ("rustc nightly\ncommit-hash: 123456789\nrelease: nightly", "host"),
    ] {
        assert!(read_tool_version(version.as_bytes()).unwrap_err().to_string().contains(missing));
    }
    assert!(read_tool_version(b"\xff").unwrap_err().to_string().contains("not Unicode"));
}

#[test]
fn portable_native_policy_refuses_noncanonical_cfg_and_rule_changing_flags() {
    for cfg in [
        vec![],
        vec!["unix".into(), "unix".into()],
        vec!["unix".into(), "debug_assertions".into()],
    ] {
        assert!(parse_cfg(&cfg).unwrap_err().to_string().contains("noncanonical native cfg"));
    }
    assert!(parse_probe_cfg(&[]).unwrap_err().to_string().contains("returned no cfg"));
    let cfg = ["debug_assertions".into(), "target_os=\"windows\"".into()];
    assert_eq!(parse_cfg(&cfg).unwrap().len(), 2);
    for flags in [
        vec!["-C".into()],
        vec!["-Ctarget-cpu=native".into()],
        vec!["-Ctarget-cpu=".into()],
        vec!["-Ctarget-cpu=local,cpu".into()],
        vec!["--cfg".into(), "unix".into()],
    ] {
        assert!(validate_flags(&flags).unwrap_err().to_string().contains("rule-changing rustflags"));
    }
    validate_flags(&["-C".into(), "target-cpu=x86-64-v3".into()]).unwrap();
    assert!(
        compiler_cfg("../target.json", &[])
            .unwrap_err()
            .to_string()
            .contains("unsupported native compiler triple")
    );
}

#[test]
#[cfg_attr(miri, ignore = "publishes a real file and checks its destination length")]
fn publishes_leg_at_size_limit() {
    let dir = tempfile::tempdir_in(".").unwrap();
    let path = dir.path().join("evidence.json");
    let pending = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
    pending.as_file().set_len(MAX_LEG_BYTES).unwrap();

    publish_leg(pending, &path).unwrap();

    assert_eq!(fs::metadata(path).unwrap().len(), MAX_LEG_BYTES);
}

#[test]
#[cfg_attr(miri, ignore = "checks that oversized file publication leaves no destination")]
fn rejects_leg_above_size_limit_without_publishing() {
    let dir = tempfile::tempdir_in(".").unwrap();
    let path = dir.path().join("evidence.json");
    let pending = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
    pending.as_file().set_len(MAX_LEG_BYTES + 1).unwrap();

    let error = publish_leg(pending, &path).unwrap_err();

    assert!(error.to_string().contains("exceeds size limit"), "{error}");
    assert!(!path.try_exists().unwrap());
}

#[test]
#[cfg_attr(miri, ignore = "checks that filesystem publication preserves existing destination bytes")]
fn preserves_existing_leg_on_publication_conflict() {
    let dir = tempfile::tempdir_in(".").unwrap();
    let path = dir.path().join("evidence.json");
    fs::write(&path, b"original evidence\n").unwrap();
    let mut pending = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
    pending.write_all(b"replacement evidence\n").unwrap();

    let error = publish_leg(pending, &path).unwrap_err();

    assert!(error.to_string().contains("cannot publish native evidence"), "{error}");
    assert_eq!(fs::read(path).unwrap(), b"original evidence\n");
}
