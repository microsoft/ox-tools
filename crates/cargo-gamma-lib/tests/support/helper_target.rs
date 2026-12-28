// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

// Bound retries even when every candidate name is already occupied.
const MAX_RESERVATION_ATTEMPTS: u32 = 32;
const HELPER_HINT: &str = "cargo::rustc-env=CARGO_GAMMA_BUILT_HELPER=";

pub fn helper_name() -> String {
    format!("gamma-helper-7{}", std::env::consts::EXE_SUFFIX)
}

pub(super) fn helper_output_dir<'out>(host: &OsStr, target: &OsStr, out: &'out Path) -> Option<&'out Path> {
    (host == target).then_some(out)
}

fn reserve_generation(out: &Path, mut create_dir: impl FnMut(&Path) -> io::Result<()>) -> Result<PathBuf, (PathBuf, io::Error)> {
    let pid = std::process::id();
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let mut attempt = 0;
    loop {
        let candidate = out.join(format!("gh-{pid:x}-{nanos:x}-{attempt:x}"));
        match create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && attempt + 1 < MAX_RESERVATION_ATTEMPTS => {
                attempt += 1;
            }
            Err(error) => return Err((candidate, error)),
        }
    }
}

pub(super) fn publish_bound_helper(
    executable: &Path,
    out: &Path,
    create_dir: impl FnMut(&Path) -> io::Result<()>,
    copy: impl FnOnce(&Path, &Path) -> io::Result<u64>,
    emit: impl FnOnce(String),
) {
    let publication = reserve_generation(out, create_dir)
        .map_err(|(path, error)| ("create directory", path, error))
        .and_then(|generation| {
            let destination = generation.join(helper_name());
            match copy(executable, &destination) {
                Ok(_) => Ok(destination),
                Err(error) => Err(("copy to", destination, error)),
            }
        });

    match publication {
        Ok(destination) => emit(format!("{HELPER_HINT}{}", destination.display())),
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
pub(super) fn published_helper_path(directives: &[String]) -> &Path {
    let [directive] = directives else {
        panic!("expected exactly one build hint, got {directives:?}");
    };
    let hint = directive
        .strip_prefix(HELPER_HINT)
        .unwrap_or_else(|| panic!("expected a build hint, got {directive:?}"));
    let path = Path::new(hint);
    assert!(path.is_absolute(), "build hint must be absolute: {hint}");
    path
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::super::workdir;
    use super::*;

    fn publish(source: &Path, out: &Path) -> PathBuf {
        let mut directives = Vec::new();
        publish_bound_helper(
            source,
            out,
            |path| fs::create_dir(path),
            |from, to| fs::copy(from, to),
            |line| directives.push(line),
        );
        published_helper_path(&directives).to_owned()
    }

    fn assert_warning(directives: &[String], operation: &str, path: &Path, cause: &str) {
        assert_eq!(
            directives,
            [format!(
                "cargo::warning=optional Gamma helper: failed to {operation} {}: {cause}; no build hint was published",
                path.display()
            )]
        );
    }

    #[test]
    fn publishes_identical_and_different_images_to_new_generations() {
        let directory = workdir("gamma-publish-");
        let out = directory.path();
        let name = helper_name();
        let legacy = out.join(&name);
        fs::write(&legacy, b"legacy").expect("seed the former flat helper path");

        let source = out.join("build-script");
        fs::write(&source, b"first").expect("write the original source image");
        let first = publish(&source, out);
        let identical = publish(&source, out);
        fs::write(&source, b"second").expect("replace the source image");
        let different = publish(&source, out);

        assert_ne!(first, identical);
        assert_ne!(first, different);
        assert_ne!(identical, different);
        for (path, contents) in [(first, b"first".as_slice()), (identical, b"first"), (different, b"second")] {
            assert_eq!(path.file_name(), Some(OsStr::new(&name)));
            assert_eq!(path.parent().and_then(Path::parent), Some(out));
            assert_eq!(fs::read(path).expect("each advertised helper still exists"), contents);
        }
        assert_eq!(fs::read(legacy).expect("the flat helper still exists"), b"legacy");
    }

    #[test]
    fn overlapping_publications_keep_disjoint_paths_and_images() {
        let directory = workdir("gamma-overlap-");
        let out = directory.path();
        let first_source = out.join("first");
        let second_source = out.join("second");
        fs::write(&first_source, b"first").expect("write the first source image");
        fs::write(&second_source, b"second").expect("write the second source image");

        let mut second = None;
        let mut directives = Vec::new();
        publish_bound_helper(
            &first_source,
            out,
            |path| fs::create_dir(path),
            |from, to| {
                second = Some(publish(&second_source, out));
                fs::copy(from, to)
            },
            |line| directives.push(line),
        );

        let first = published_helper_path(&directives);
        let second = second.expect("the first copy callback published the second image");
        assert_ne!(first, second);
        assert_eq!(fs::read(first).expect("the first image was published"), b"first");
        assert_eq!(fs::read(second).expect("the second image was published"), b"second");
    }

    #[test]
    fn retries_a_collision_without_adopting_the_existing_generation() {
        let directory = workdir("gamma-collision-");
        let out = directory.path();
        let source = out.join("build-script");
        fs::write(&source, b"new").expect("write the source image");
        let name = helper_name();
        let mut candidates = Vec::new();
        let mut copies = Vec::new();
        let mut directives = Vec::new();
        publish_bound_helper(
            &source,
            out,
            |path| {
                if candidates.is_empty() {
                    fs::create_dir(path).expect("occupy the first candidate");
                    fs::write(path.join(&name), b"old").expect("seed the occupied generation");
                }
                candidates.push(path.to_owned());
                fs::create_dir(path)
            },
            |from, to| {
                copies.push(to.to_owned());
                fs::copy(from, to)
            },
            |line| directives.push(line),
        );

        let [occupied, winner] = candidates.as_slice() else {
            panic!("expected one retry, got {candidates:?}");
        };
        assert_ne!(occupied, winner);
        let path = published_helper_path(&directives);
        let expected = winner.join(&name);
        assert_eq!(path, expected.as_path());
        assert_eq!(copies, [expected]);
        assert_eq!(fs::read(path).expect("copy succeeded in the winning generation"), b"new");
        assert_eq!(fs::read(occupied.join(name)).expect("the occupied generation still exists"), b"old");
    }

    #[test]
    fn repeated_reservation_collisions_warn_without_copying() {
        let mut attempts = Vec::new();
        let mut directives = Vec::new();
        publish_bound_helper(
            Path::new("build-script"),
            Path::new("out"),
            |path| {
                attempts.push(path.to_owned());
                assert!(attempts.len() <= 32, "reservation did not stop after 32 collisions");
                Err(io::Error::new(io::ErrorKind::AlreadyExists, "occupied generation"))
            },
            |_, _| panic!("reservation exhaustion must not copy"),
            |line| directives.push(line),
        );
        assert_eq!(attempts.len(), 32);
        assert_warning(&directives, "create directory", &attempts[31], "occupied generation");
    }

    #[test]
    fn failed_publication_warns_without_publishing_a_hint() {
        let directory = workdir("gamma-failed-copy-");
        let out = directory.path();
        let source = out.join("build-script");
        fs::write(&source, b"old").expect("write the original source image");
        let prior = publish(&source, out);

        let mut denied = Vec::new();
        let mut directives = Vec::new();
        publish_bound_helper(
            &source,
            out,
            |path| {
                denied.push(path.to_owned());
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "access\r\ndenied"))
            },
            |_, _| panic!("a failed reservation must not copy"),
            |line| directives.push(line),
        );
        let [path] = denied.as_slice() else {
            panic!("a non-collision failure must not retry: {denied:?}");
        };
        assert_warning(&directives, "create directory", path, "access  denied");
        assert_eq!(fs::read(&prior).expect("the previous publication remains usable"), b"old");

        let missing = out.join("missing");
        for partial in [false, true] {
            let mut failure = None;
            let mut directives = Vec::new();
            publish_bound_helper(
                if partial { &source } else { &missing },
                out,
                |path| fs::create_dir(path),
                |from, to| {
                    let error = if partial {
                        fs::write(to, b"partial").expect("write an incomplete image before failing");
                        io::Error::other("copy\r\ninterrupted")
                    } else {
                        let error = fs::copy(from, to).expect_err("the source image does not exist");
                        assert_eq!(error.kind(), io::ErrorKind::NotFound);
                        error
                    };
                    failure = Some((to.to_owned(), error.to_string()));
                    Err(error)
                },
                |line| directives.push(line),
            );

            let (path, cause) = failure.expect("the injected copy callback reported the failure");
            assert_ne!(path, prior);
            assert_warning(&directives, "copy to", &path, if partial { "copy  interrupted" } else { &cause });
            if partial {
                assert_eq!(fs::read(path).expect("the failed generation is left unadvertised"), b"partial");
            }
            assert_eq!(fs::read(&prior).expect("the previous publication remains usable"), b"old");
        }
    }
}
