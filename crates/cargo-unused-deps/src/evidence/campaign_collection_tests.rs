// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

#[test]
fn configuration_discovery_preserves_filenames_precedence_and_every_error_boundary() {
    let directory = tempfile::tempdir().expect("configuration fixture exists");
    let current = directory.path().join("child");
    let home = directory.path().join("home");
    let paths = cargo_config_paths_with(&current, Some(home.clone()));
    let mut expected = current
        .ancestors()
        .flat_map(|ancestor| [ancestor.join(".cargo").join("config.toml"), ancestor.join(".cargo").join("config")])
        .collect::<Vec<_>>();
    expected.extend([home.join("config.toml"), home.join("config")]);
    assert_eq!(paths, expected);
    let error = ensure_no_configured_workspace_wrapper_with(Err(std::io::Error::other("cwd unavailable")), |_| {
        panic!("cwd failure stops discovery")
    })
    .expect_err("cwd errors propagate");
    assert!(
        error
            .to_string()
            .contains("failed to locate the current directory for Cargo configuration discovery"),
        "{error}"
    );
    let config = directory.path().join("config");
    for contents in [
        b"\xff".as_slice(),
        b"not valid toml ]".as_slice(),
        b"[build]\nrustc-workspace-wrapper='wrapper'\n".as_slice(),
    ] {
        fs::write(&config, contents).expect("configuration fixture is writable");
        let error =
            ensure_no_configured_workspace_wrapper_with(Ok(current.clone()), |_| vec![directory.path().join("absent"), config.clone()])
                .expect_err("read, parse, and configured-wrapper errors propagate");
        assert!(error.to_string().contains(config.to_string_lossy().as_ref()), "{error}");
    }
    fs::write(&config, "[build]\nrustc-wrapper='outer'\n").expect("unrelated wrapper fixture exists");
    ensure_no_configured_workspace_wrapper_with(Ok(current.clone()), |_| vec![config.clone()]).expect("outer wrappers remain supported");
    for selected_key in ["CARGO_HOME", "HOME", "USERPROFILE"] {
        let selected = cargo_home_with(&current, |key| (key == selected_key).then(|| home.clone().into_os_string()));
        assert_eq!(
            selected,
            Some(if selected_key == "CARGO_HOME" {
                home.clone()
            } else {
                home.join(".cargo")
            })
        );
    }
}
