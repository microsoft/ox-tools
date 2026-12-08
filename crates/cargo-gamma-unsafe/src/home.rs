// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Native user-home lookup without consulting process environment variables.

use std::io;
use std::path::PathBuf;

use crate::{PlatformError, Situation};

/// Resolves the current user's OS home independently of `HOME` and `USERPROFILE`.
///
/// # Errors
///
/// Returns the native lookup error when the user profile cannot be resolved.
pub fn native_home_dir() -> Result<PathBuf, PlatformError> {
    resolve_home(native_home)
}

fn resolve_home(lookup: impl FnOnce() -> io::Result<PathBuf>) -> Result<PathBuf, PlatformError> {
    lookup().map_err(|cause| PlatformError::because_static(Situation::Refused, "could not resolve the operating-system user home", cause))
}

#[cfg(not(any(unix, windows)))]
fn native_home() -> io::Result<PathBuf> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "native user-home lookup is unavailable on this platform",
    ))
}

#[cfg(unix)]
fn native_home() -> io::Result<PathBuf> {
    // SAFETY: getuid reads this process's real user id and has no failure mode.
    passwd_home(unsafe { libc::getuid() }, 1024)
}

#[cfg(unix)]
fn passwd_home(user: libc::uid_t, initial_size: usize) -> io::Result<PathBuf> {
    use std::ffi::{CStr, OsString};
    use std::os::unix::ffi::OsStringExt as _;

    let mut buffer = vec![0_u8; initial_size];
    loop {
        let mut record = core::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut found = core::ptr::null_mut();
        // SAFETY: record and found are writable; buffer owns exactly the supplied
        // length and remains alive while the returned pw_dir string is copied.
        let status = unsafe { libc::getpwuid_r(user, record.as_mut_ptr(), buffer.as_mut_ptr().cast(), buffer.len(), &mut found) };
        if status == libc::ERANGE {
            let size = buffer
                .len()
                .checked_mul(2)
                .ok_or_else(|| io::Error::other("user-home record is too large"))?;
            buffer.resize(size, 0);
            continue;
        }
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status));
        }
        if found.is_null() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "current user has no home-directory record"));
        }
        // SAFETY: successful getpwuid_r initialized record and its NUL-terminated
        // pw_dir points into the live buffer. Copy before returning.
        let path = unsafe { CStr::from_ptr((*found).pw_dir) }.to_bytes().to_vec();
        return Ok(OsString::from_vec(path).into());
    }
}

#[cfg(windows)]
fn native_home() -> io::Result<PathBuf> {
    // The documented current-process token pseudo-handle needs no closing.
    let token = core::ptr::without_provenance_mut(usize::MAX - 3);
    profile_home(token, 1024)
}

#[cfg(windows)]
fn profile_home(token: windows_sys::Win32::Foundation::HANDLE, initial_size: u32) -> io::Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt as _;

    use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
    use windows_sys::Win32::UI::Shell::GetUserProfileDirectoryW;

    let mut size = initial_size;
    loop {
        let mut buffer = vec![0_u16; size as usize];
        // SAFETY: token is only passed to Windows, which validates it. The buffer
        // owns size writable UTF-16 elements, and size is a writable length.
        if unsafe { GetUserProfileDirectoryW(token, buffer.as_mut_ptr(), &mut size) } != 0 {
            return Ok(OsString::from_wide(&buffer[..size as usize - 1]).into());
        }
        let failure = io::Error::last_os_error();
        if failure.raw_os_error().map(i64::from) != Some(i64::from(ERROR_INSUFFICIENT_BUFFER)) {
            return Err(failure);
        }
    }
}

#[cfg(test)]
#[cfg(not(miri))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use core::error::Error as _;

    use super::*;

    #[test]
    fn git_metadata_native_home_lookup_retries_a_small_buffer_and_preserves_errors() {
        let expected = native_home_dir().unwrap();
        #[cfg(windows)]
        {
            let token = core::ptr::without_provenance_mut(usize::MAX - 3);
            assert_eq!(profile_home(token, 1).unwrap(), expected);
            let failure = profile_home(core::ptr::null_mut(), 1).unwrap_err();
            assert_eq!(failure.raw_os_error(), Some(6));
        }
        #[cfg(unix)]
        {
            // SAFETY: getuid is an infallible read of the current real uid.
            assert_eq!(passwd_home(unsafe { libc::getuid() }, 1).unwrap(), expected);
            let failure = passwd_home(libc::uid_t::MAX, 1).unwrap_err();
            assert_eq!(failure.kind(), io::ErrorKind::NotFound);
        }
        let failure = resolve_home(|| Err(io::Error::new(io::ErrorKind::NotFound, "fixture user absent"))).unwrap_err();
        assert_eq!(failure.situation(), Situation::Refused);
        assert_eq!(
            failure.source().unwrap().downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::NotFound
        );
    }
}
