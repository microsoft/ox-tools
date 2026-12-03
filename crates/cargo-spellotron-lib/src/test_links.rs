// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Symbolic links for tests, made the same way on every platform the tests run on.
//!
//! Windows grants unprivileged users symbolic links only in Developer Mode; the hosted runners
//! that run the tests and the mutation campaigns have the privilege. The helpers panic rather than
//! skip, so a security test never passes without exercising the link it is about.

use std::io;
use std::path::Path;

/// Makes `link` a symbolic link to the directory `target`.
pub(crate) fn symlink_dir(target: impl AsRef<Path>, link: impl AsRef<Path>) {
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(target, link);
    #[cfg(windows)]
    let made = std::os::windows::fs::symlink_dir(target, link);
    succeed(made);
}

/// Makes `link` a symbolic link to the file `target`.
pub(crate) fn symlink_file(target: impl AsRef<Path>, link: impl AsRef<Path>) {
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(target, link);
    #[cfg(windows)]
    let made = std::os::windows::fs::symlink_file(target, link);
    succeed(made);
}

fn succeed(made: io::Result<()>) {
    if let Err(error) = made {
        panic!(
            "cannot create a symbolic link for this test ({error}); on Windows, enable Developer Mode or run with the \
             SeCreateSymbolicLinkPrivilege privilege"
        );
    }
}
