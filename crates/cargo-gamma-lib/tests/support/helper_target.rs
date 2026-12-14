// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

pub fn helper_name() -> String {
    format!("gamma-helper-7{}", std::env::consts::EXE_SUFFIX)
}

pub fn bound_helper_path(host: &OsStr, target: &OsStr, out: &Path) -> Option<PathBuf> {
    (host == target).then(|| out.join(helper_name()))
}

pub(super) fn publish_bound_helper(
    executable: &Path,
    destination: &Path,
    mut read: impl FnMut(&Path) -> io::Result<Vec<u8>>,
    copy: impl FnOnce(&Path, &Path) -> io::Result<u64>,
    emit: impl FnOnce(String),
) {
    let publication = read(executable)
        .map_err(|error| ("read source", executable, error))
        .and_then(|image| {
            match read(destination) {
                // An unchanged helper may still be running, so do not open it for writing.
                Ok(existing) if existing == image => return Ok(()),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(("read destination", destination, error)),
            }
            copy(executable, destination)
                .map(|_| ())
                .map_err(|error| ("copy to", destination, error))
        });

    match publication {
        Ok(()) => emit(format!("cargo::rustc-env=CARGO_GAMMA_BUILT_HELPER={}", destination.display())),
        Err((operation, path, error)) => {
            let warning = format!(
                "cargo::warning=optional Gamma helper: failed to {operation} {}: {error}; no build hint was published",
                path.display()
            );
            emit(warning.replace(['\r', '\n'], " "));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishes_missing_identical_and_different_images() {
        let source = Path::new("build-script");
        let destination = Path::new("gamma-helper");
        let current = b"current".as_slice();

        for (existing, expected_copies) in [(None, 1), (Some(current), 0), (Some(b"old".as_slice()), 1)] {
            let mut reads = Vec::new();
            let mut copies = Vec::new();
            let mut directives = Vec::new();
            publish_bound_helper(
                source,
                destination,
                |path| {
                    reads.push(path.to_owned());
                    if path == source {
                        Ok(current.to_vec())
                    } else {
                        existing.map(<[u8]>::to_vec).ok_or_else(|| io::ErrorKind::NotFound.into())
                    }
                },
                |from, to| {
                    copies.push((from.to_owned(), to.to_owned()));
                    Ok(7)
                },
                |line| directives.push(line),
            );

            assert_eq!(reads, [source.to_owned(), destination.to_owned()]);
            assert_eq!(copies, vec![(source.to_owned(), destination.to_owned()); expected_copies]);
            assert_eq!(directives, ["cargo::rustc-env=CARGO_GAMMA_BUILT_HELPER=gamma-helper"]);
        }
    }

    #[test]
    fn failed_publication_warns_without_publishing_a_hint() {
        let source = Path::new("build-script");
        let destination = Path::new("gamma-helper");
        let cause = "injected I/O failure";
        for (source_error, destination_error, expected_reads, expected_copy, expected_operation) in [
            (
                Some(io::ErrorKind::NotFound),
                None,
                ["read source"].as_slice(),
                false,
                "read source build-script",
            ),
            (
                None,
                Some(io::ErrorKind::PermissionDenied),
                ["read source", "read destination"].as_slice(),
                false,
                "read destination gamma-helper",
            ),
            (
                None,
                None,
                ["read source", "read destination"].as_slice(),
                true,
                "copy to gamma-helper",
            ),
        ] {
            let mut reads = Vec::new();
            let mut copied = false;
            let mut directives = Vec::new();
            publish_bound_helper(
                source,
                destination,
                |path| {
                    let (operation, error, bytes) = if path == source {
                        ("read source", source_error, b"current".as_slice())
                    } else {
                        assert_eq!(path, destination);
                        ("read destination", destination_error, b"old".as_slice())
                    };
                    reads.push(operation);
                    error.map_or_else(|| Ok(bytes.to_vec()), |kind| Err(io::Error::new(kind, cause)))
                },
                |from, to| {
                    assert_eq!((from, to), (source, destination));
                    copied = true;
                    Err(io::Error::new(io::ErrorKind::PermissionDenied, cause))
                },
                |line| directives.push(line),
            );

            assert_eq!(reads.as_slice(), expected_reads);
            assert_eq!(copied, expected_copy);
            assert_eq!(
                directives,
                [format!(
                    "cargo::warning=optional Gamma helper: failed to {expected_operation}: {cause}; no build hint was published"
                )]
            );
        }
    }
}
