// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Settings written in a Cargo manifest rather than in a configuration file.

use std::fs;

use camino::{Utf8Path, Utf8PathBuf};

use super::RawConfig;
use crate::Error;
use crate::path::project_ancestors;

/// The name of the Cargo manifest settings may also be written in.
pub const MANIFEST_NAME: &str = "Cargo.toml";

/// The settings written in the Cargo manifests at and above `directory`, up to the root of the
/// repository `directory` is in, outermost first.
///
/// A Rust project already has a file that everyone knows how to find and that reviewers already
/// read, and for a small project one table in it is the whole configuration. Supporting it costs a
/// layer and saves a file.
///
/// Every ancestor is consulted rather than only the nearest, because a workspace root and one of
/// its members are two manifests with two legitimate things to say, and the member — being nearer
/// — wins where they disagree. Within one manifest, `[package.metadata.spellotron]` beats
/// `[workspace.metadata.spellotron]` for the same reason.
///
/// # Errors
///
/// Fails if a repository marker cannot be inspected, a manifest is unreadable or is not valid TOML, or its `spellotron` table names a
/// setting that does not exist. A manifest with no such table contributes no layer at all, which
/// is the case for almost every manifest the walk will meet.
pub fn manifest_layers(directory: &Utf8Path) -> Result<Vec<(Utf8PathBuf, RawConfig)>, Error> {
    manifest_layers_with(directory, Utf8Path::try_exists, |path| {
        if !path.is_file() {
            return Ok(None);
        }

        fs::read_to_string(path).map(Some).map_err(|source| Error::Io {
            operation: crate::IoOperation::Read,
            path: path.to_owned(),
            source,
        })
    })
}

/// [`manifest_layers`], with `read` returning a manifest's text, or `None` where there is none.
fn manifest_layers_with(
    directory: &Utf8Path,
    marker_exists: impl FnMut(&Utf8Path) -> std::io::Result<bool>,
    mut read: impl FnMut(&Utf8Path) -> Result<Option<String>, Error>,
) -> Result<Vec<(Utf8PathBuf, RawConfig)>, Error> {
    let mut found = Vec::new();

    for ancestor in project_ancestors(directory, marker_exists) {
        let path = ancestor?.join(MANIFEST_NAME);
        let Some(text) = read(&path)? else {
            continue;
        };

        for raw in manifest_settings(&path, &text)? {
            found.push((path.clone(), raw));
        }
    }

    // `ancestors` walks inwards out, and layering runs the other way.
    found.reverse();

    Ok(found)
}

/// The `spellotron` metadata tables of one manifest, workspace first.
fn manifest_settings(path: &Utf8Path, text: &str) -> Result<Vec<RawConfig>, Error> {
    let manifest: Manifest = toml::from_str(text).map_err(|error| Error::Config {
        path: path.to_owned(),
        detail: error.to_string(),
    })?;

    Ok([manifest.workspace, manifest.package]
        .into_iter()
        .filter_map(|section| section?.metadata?.spellotron)
        .collect())
}

/// As much of a Cargo manifest as this tool has any business reading.
#[derive(serde::Deserialize)]
struct Manifest {
    workspace: Option<Metadata>,
    package: Option<Metadata>,
}

#[derive(serde::Deserialize)]
struct Metadata {
    metadata: Option<Tables>,
}

#[derive(serde::Deserialize)]
struct Tables {
    spellotron: Option<RawConfig>,
}

#[cfg(test)]
mod tests {
    use std::fs;

    use camino::{Utf8Path, Utf8PathBuf};

    use super::{MANIFEST_NAME, manifest_layers, manifest_layers_with, manifest_settings};
    use crate::Error;
    use crate::config::harness::temp;
    use crate::config::{Source, layers_for};

    #[test]
    fn a_manifest_that_cannot_be_read_is_reported_by_name() {
        let (_guard, root) = temp();
        let path = root.join(MANIFEST_NAME);

        // Not UTF-8, which is the one way a file that exists and is readable still cannot be read
        // as text — and the failure a caller has to be told about rather than have skipped.
        fs::write(&path, [0x5b, 0x70, 0xff, 0xfe, 0x5d]).expect("written");

        let error = manifest_layers(&root).expect_err("a manifest that is not text is an error");

        assert!(matches!(error, Error::Io { .. }), "{error}");
        assert!(error.to_string().contains(MANIFEST_NAME), "{error}");
    }

    #[test]
    fn settings_written_in_a_cargo_manifest_are_a_layer_of_their_own() {
        let (_guard, root) = temp();
        fs::write(
            root.join(MANIFEST_NAME),
            "[package]\nname = \"thing\"\n\n[package.metadata.spellotron]\noptions.min-length = 6\n",
        )
        .expect("written");

        let layers = layers_for(&root).expect("the manifest is read");
        let sources: Vec<Source> = layers.entries().iter().map(|(source, _)| source.clone()).collect();

        assert_eq!(sources, [Source::Manifest(root.join(MANIFEST_NAME))]);
        assert_eq!(layers.resolve(None).expect("resolves").config.min_length, 6);
    }

    #[test]
    fn a_package_table_beats_the_workspace_table_above_it() {
        let (_guard, root) = temp();
        fs::write(
            root.join(MANIFEST_NAME),
            "[workspace]\nmembers = [\"member\"]\n\n[workspace.metadata.spellotron]\noptions.min-length = 6\n",
        )
        .expect("written");

        let member = root.join("member");
        fs::create_dir_all(&member).expect("created");
        fs::write(
            member.join(MANIFEST_NAME),
            "[package]\nname = \"member\"\n\n[package.metadata.spellotron]\noptions.min-length = 8\n",
        )
        .expect("written");

        let config = layers_for(&member)
            .expect("both manifests are read")
            .resolve(None)
            .expect("resolves")
            .config;

        assert_eq!(config.min_length, 8);
    }

    #[test]
    fn both_tables_of_one_manifest_are_read_with_the_package_winning() {
        let raw = manifest_settings(
            Utf8Path::new("Cargo.toml"),
            "[workspace.metadata.spellotron]\noptions.min-length = 6\n\n[package.metadata.spellotron]\noptions.min-length = 8\n",
        )
        .expect("both tables parse");

        let lengths: Vec<Option<usize>> = raw
            .iter()
            .map(|raw| {
                let options = raw.options.as_ref()?;
                options.min_length
            })
            .collect();

        assert_eq!(lengths, [Some(6), Some(8)], "workspace first, so the package layers over it");
    }

    #[test]
    fn a_directory_without_a_manifest_still_reads_the_manifests_above_it() {
        let (_guard, root) = temp();
        fs::write(
            root.join(MANIFEST_NAME),
            "[workspace]\n\n[workspace.metadata.spellotron]\noptions.min-length = 6\n",
        )
        .expect("written");
        let nested = root.join("crates").join("member");
        fs::create_dir_all(&nested).expect("created");

        let layers = manifest_layers(&nested).expect("the ancestor manifest is read");

        let paths: Vec<_> = layers.iter().map(|(path, _raw)| path.clone()).collect();
        assert_eq!(paths, [root.join(MANIFEST_NAME)]);
    }

    #[test]
    fn manifests_above_the_repository_root_are_not_read() {
        let manifests = [
            ("outer/Cargo.toml", "[workspace.metadata.spellotron]\noptions.min-length = 6\n"),
            (
                "outer/repository/Cargo.toml",
                "[workspace.metadata.spellotron]\noptions.min-length = 8\n",
            ),
        ];

        let layers = manifest_layers_with(
            Utf8Path::new("outer/repository/crates/member"),
            |marker: &Utf8Path| Ok(marker == "outer/repository/.git"),
            |path| {
                Ok(manifests
                    .iter()
                    .find(|(name, _text)| path == *name)
                    .map(|(_name, text)| (*text).to_owned()))
            },
        )
        .expect("the repository manifest is read");

        let paths: Vec<_> = layers.iter().map(|(path, _raw)| path.clone()).collect();
        assert_eq!(paths, [Utf8PathBuf::from("outer/repository/Cargo.toml")]);
    }

    #[test]
    fn a_manifest_with_nothing_to_say_contributes_no_layer() {
        let (_guard, root) = temp();
        fs::write(root.join(MANIFEST_NAME), "[package]\nname = \"thing\"\n").expect("written");

        assert!(layers_for(&root).expect("the manifest is read").entries().is_empty());
    }

    #[test]
    fn an_unreadable_repository_marker_prevents_manifest_lookup() {
        let start = Utf8Path::new("outer/repository");
        let error = manifest_layers_with(
            start,
            |_| Err(std::io::ErrorKind::PermissionDenied.into()),
            |_| panic!("no manifest may be read after marker inspection fails"),
        )
        .expect_err("marker errors must reach the caller");
        assert!(matches!(error, Error::Io { operation: crate::IoOperation::Read, path, source }
            if path == start.join(".git") && source.kind() == std::io::ErrorKind::PermissionDenied));
    }

    #[test]
    fn a_setting_a_manifest_invents_is_refused_like_one_in_a_configuration_file() {
        // The manifest is a configuration file with a longer name, and a typo in it must not be
        // read as silence.
        let error = manifest_settings(
            Utf8Path::new("Cargo.toml"),
            "[package.metadata.spellotron]\noptions.min-lenght = 6\n",
        )
        .expect_err("an unknown key is refused");

        assert!(matches!(error, Error::Config { .. }), "{error}");
        assert!(error.to_string().contains("Cargo.toml"), "{error}");
    }

    #[test]
    fn a_manifest_that_is_not_valid_toml_names_itself() {
        let (_guard, root) = temp();
        fs::write(root.join(MANIFEST_NAME), "[package\n").expect("written");

        let error = layers_for(&root).expect_err("a malformed manifest is an error");

        assert!(error.to_string().contains(MANIFEST_NAME), "{error}");
    }
}
