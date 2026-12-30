// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Serialize publication by physical destination, independent of the campaign cache.

use std::fs::File;
use std::io::{self, ErrorKind, Write};

use camino::Utf8Path;

#[cfg(unix)]
use super::reject_foreign_writers;
use super::{CacheKind, claim, create_private_dir_all, reject_linked_cache, validate_cache_owner};
use crate::Result;
use crate::error::error;

pub(super) const HINTS_LOCK_DIR: &str = ".cargo-gamma-hints";

/// Resolve the output with [`crate::paths::physical`] before calling. Publish to that same
/// destination and hold the handle through verification and recovery. Only the physical
/// parent determines the lock, so cache settings and case aliases of new files cannot split it.
pub(crate) fn claim_hints_destination(destination: &Utf8Path) -> Result<File> {
    let parent = destination
        .parent()
        .ok_or_else(|| error!("the hints output `{destination}` needs a filename").usage())?;
    let base = parent.join(HINTS_LOCK_DIR);
    if destination.iter().any(|part| part.eq_ignore_ascii_case(HINTS_LOCK_DIR)) {
        return Err(error!("the hints output `{destination}` overlaps the reserved publication lock directory").usage());
    }
    let context = |mut failure: crate::error::Error| {
        if failure.is_usage() {
            failure.set_message(format!(
                "the publication lock directory `{base}` for hints output `{destination}` is not a private directory"
            ));
        } else {
            failure.set_message(format!(
                "could not prepare the publication lock at `{base}` for hints output `{destination}`"
            ));
        }
        failure
    };
    if crate::paths::physical(&base).map_err(context)? != base {
        return Err(error!("the publication lock directory `{base}` for hints output `{destination}` is a link").usage());
    }
    create_private_dir_all(&base).map_err(|cause| {
        error!("could not create the publication lock directory `{base}` for hints output `{destination}`").caused_by(cause)
    })?;
    reject_linked_cache(&base).map_err(context)?;
    #[cfg(unix)]
    reject_foreign_writers(&base).map_err(context)?;
    let path = base.join("lock");
    if crate::paths::physical(&path).map_err(context)? != path {
        return Err(error!("the publication lock `{path}` for hints output `{destination}` is a link").usage());
    }
    let lock = claim(&base).map_err(|mut failure| {
        if failure.is_usage() {
            failure.set_message(format!(
                "another `cargo gamma` run is publishing hints in `{parent}`. Retry publication of `{destination}` after it finishes."
            ));
        } else {
            failure.set_message(format!("could not lock `{path}` for hints output `{destination}`"));
        }
        failure
    })?;
    validate_cache_owner(parent, &base, CacheKind::Hints).map_err(|mut failure| {
        if failure.is_usage() {
            failure.set_message(format!(
                "the publication lock for hints output `{destination}` has an invalid or mismatched owner marker in `{base}`"
            ));
        } else {
            failure.set_message(format!(
                "could not establish ownership of the publication lock for hints output `{destination}` in `{base}`"
            ));
        }
        failure
    })?;
    // Never overwrite an existing rule or write through a link in a reused lock directory.
    ignore_lock_files(&base, destination, File::create_new(base.join(".gitignore"))).map(|()| lock)
}

fn ignore_lock_files(base: &Utf8Path, destination: &Utf8Path, created: io::Result<impl Write>) -> Result<()> {
    match created {
        Ok(mut file) => file.write_all(b"*\n"),
        Err(cause) if cause.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(cause) => Err(cause),
    }
    .map_err(|cause| error!("could not ignore publication lock files in `{base}` for hints output `{destination}`").caused_by(cause))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::error::Error as _;

    use super::*;

    #[test]
    fn ignore_rule_failures_identify_the_lock_and_output_and_preserve_the_io_error() {
        let base = Utf8Path::new("ci/.cargo-gamma-hints");
        let destination = Utf8Path::new("ci/shared.yaml");
        let denied = Err::<File, _>(io::Error::from(ErrorKind::PermissionDenied));
        for (result, kind) in [
            (ignore_lock_files(base, destination, denied), ErrorKind::PermissionDenied),
            (ignore_lock_files(base, destination, Ok(&mut [][..])), ErrorKind::WriteZero),
        ] {
            let failure = result.unwrap_err();
            assert!(!failure.is_usage());
            assert!(failure.message().contains(base.as_str()), "{failure}");
            assert!(failure.message().contains(destination.as_str()), "{failure}");
            assert_eq!(failure.source().unwrap().downcast_ref::<io::Error>().unwrap().kind(), kind);
        }
    }
}
