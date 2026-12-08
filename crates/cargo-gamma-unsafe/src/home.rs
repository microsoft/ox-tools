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
    passwd_home_with(user, initial_size, |user, record, buffer, found| {
        // SAFETY: record and found are writable; buffer owns exactly the supplied
        // length and remains alive while the returned home bytes are copied.
        unsafe {
            libc::getpwuid_r(
                user,
                core::ptr::from_mut(record),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                core::ptr::from_mut(found),
            )
        }
    })
}

#[cfg(unix)]
fn passwd_home_with(
    user: libc::uid_t,
    initial_size: usize,
    mut lookup: impl FnMut(libc::uid_t, &mut libc::passwd, &mut [u8], &mut *mut libc::passwd) -> i32,
) -> io::Result<PathBuf> {
    use std::ffi::{CStr, OsString};
    use std::os::unix::ffi::OsStringExt as _;

    let mut buffer = vec![0_u8; initial_size];
    loop {
        // SAFETY: libc::passwd contains only integer and raw-pointer fields.
        // Their zero values are valid; no field is dereferenced before lookup.
        let mut record: libc::passwd = unsafe { core::mem::zeroed() };
        let mut found = core::ptr::null_mut();
        let status = lookup(user, &mut record, &mut buffer, &mut found);
        if status == libc::ERANGE {
            buffer.resize(larger_home_buffer(buffer.len())?, 0);
            continue;
        }
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status));
        }
        if found.is_null() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "current user has no home-directory record"));
        }
        let bytes = record
            .pw_dir
            .addr()
            .checked_sub(buffer.as_ptr().addr())
            .and_then(|offset| buffer.get(offset..))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "user home is outside its lookup buffer"))?;
        let path = CStr::from_bytes_until_nul(bytes)
            .map_err(|cause| io::Error::new(io::ErrorKind::InvalidData, cause))?
            .to_bytes()
            .to_vec();
        return Ok(OsString::from_vec(path).into());
    }
}

#[cfg(unix)]
fn larger_home_buffer(size: usize) -> io::Result<usize> {
    size.checked_mul(2).ok_or_else(|| io::Error::other("user-home record is too large"))
}

#[cfg(windows)]
fn native_home() -> io::Result<PathBuf> {
    // The documented current-process token pseudo-handle needs no closing.
    let token = core::ptr::without_provenance_mut(usize::MAX - 3);
    profile_home(token)
}

#[cfg(windows)]
fn profile_home(token: windows_sys::Win32::Foundation::HANDLE) -> io::Result<PathBuf> {
    use windows_sys::Win32::UI::Shell::GetUserProfileDirectoryW;

    profile_home_with(|buffer, size| {
        let output = if buffer.is_empty() {
            core::ptr::null_mut()
        } else {
            buffer.as_mut_ptr()
        };
        // SAFETY: token is only passed to Windows, which validates it. The buffer
        // owns the supplied number of UTF-16 elements; an empty buffer queries
        // the required length, and size is writable for the returned length.
        if unsafe { GetUserProfileDirectoryW(token, output, core::ptr::from_mut(size)) } != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    })
}

#[cfg(windows)]
fn profile_home_with(mut lookup: impl FnMut(&mut [u16], &mut u32) -> io::Result<()>) -> io::Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt as _;

    use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;

    let mut size = 0;
    loop {
        let mut buffer = vec![0_u16; size as usize];
        match lookup(&mut buffer, &mut size) {
            Ok(()) => {
                let path = buffer
                    .get(..size as usize)
                    .and_then(|path| path.strip_suffix(&[0]))
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "native user profile is not a terminated path"))?;
                return Ok(OsString::from_wide(path).into());
            }
            Err(failure) if failure.raw_os_error().map(i64::from) == Some(i64::from(ERROR_INSUFFICIENT_BUFFER)) => {}
            Err(failure) => return Err(failure),
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use core::error::Error as _;

    use super::*;

    #[test]
    #[cfg(feature = "system-tests")]
    #[cfg_attr(miri, ignore = "queries the provisioned native account/profile database")]
    fn git_metadata_native_home_lookup_retries_a_small_buffer_and_preserves_errors() {
        let expected = native_home_dir().unwrap();
        #[cfg(windows)]
        {
            let token = core::ptr::without_provenance_mut(usize::MAX - 3);
            assert_eq!(profile_home(token).unwrap(), expected);
        }
        #[cfg(unix)]
        {
            // SAFETY: getuid is an infallible read of the current real uid.
            assert_eq!(passwd_home(unsafe { libc::getuid() }, 1).unwrap(), expected);
        }
    }

    #[test]
    fn git_metadata_native_home_failure_preserves_platform_error() {
        let failure = resolve_home(|| Err(io::Error::new(io::ErrorKind::NotFound, "fixture user absent"))).unwrap_err();
        assert_eq!(failure.situation(), Situation::Refused);
        let cause = failure.source().unwrap().downcast_ref::<io::Error>().unwrap();
        assert_eq!(cause.kind(), io::ErrorKind::NotFound);
        assert_eq!(cause.to_string(), "fixture user absent");
        assert_eq!(failure.to_string(), "could not resolve the operating-system user home");
    }

    #[test]
    #[cfg(windows)]
    fn git_metadata_profile_home_copies_exact_native_path_after_size_query() {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt as _;

        use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;

        let mut calls = 0;
        let home = profile_home_with(|buffer, size| {
            calls += 1;
            match calls {
                1 => {
                    assert!(buffer.is_empty());
                    assert_eq!(*size, 0);
                    *size = 6;
                    Err(io::Error::from_raw_os_error(i32::try_from(ERROR_INSUFFICIENT_BUFFER).unwrap()))
                }
                2 => {
                    assert_eq!(*size, 6);
                    assert_eq!(buffer.len(), 6);
                    buffer.copy_from_slice(&[67, 58, 92, 0xd800, 120, 0]);
                    Ok(())
                }
                _ => panic!("a successful profile lookup must not retry"),
            }
        })
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(home, PathBuf::from(OsString::from_wide(&[67, 58, 92, 0xd800, 120])));
    }

    #[test]
    #[cfg(windows)]
    fn git_metadata_profile_home_returns_native_errors_without_unbounded_retry() {
        use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;

        for resize_first in [false, true] {
            let mut calls = 0;
            let failure = profile_home_with(|_, size| {
                calls += 1;
                assert!(calls <= if resize_first { 2 } else { 1 }, "a non-buffer error must not retry");
                if resize_first && calls == 1 {
                    *size = 2;
                    Err(io::Error::from_raw_os_error(i32::try_from(ERROR_INSUFFICIENT_BUFFER).unwrap()))
                } else {
                    Err(io::Error::from_raw_os_error(5))
                }
            })
            .unwrap_err();
            assert_eq!(failure.raw_os_error(), Some(5));
            assert_eq!(calls, if resize_first { 2 } else { 1 });
        }
    }

    #[test]
    #[cfg(windows)]
    fn git_metadata_profile_home_rejects_out_of_bounds_or_unterminated_output() {
        use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;

        for returned_size in [2, 4] {
            let mut calls = 0;
            let failure = profile_home_with(|buffer, size| {
                calls += 1;
                match calls {
                    1 => {
                        *size = 3;
                        Err(io::Error::from_raw_os_error(i32::try_from(ERROR_INSUFFICIENT_BUFFER).unwrap()))
                    }
                    2 => {
                        buffer.copy_from_slice(&[67, 58, 0]);
                        *size = returned_size;
                        Ok(())
                    }
                    _ => panic!("invalid native output must not retry"),
                }
            })
            .unwrap_err();
            assert_eq!(failure.kind(), io::ErrorKind::InvalidData);
            assert_eq!(failure.to_string(), "native user profile is not a terminated path");
            assert_eq!(calls, 2);
        }
    }

    #[test]
    #[cfg(unix)]
    fn git_metadata_account_home_preserves_lookup_errors_and_rejects_invalid_buffers() {
        let failure = passwd_home_with(7, 1, |user, _, _, _| {
            assert_eq!(user, 7);
            libc::EIO
        })
        .unwrap_err();
        assert_eq!(failure.raw_os_error(), Some(libc::EIO));
        let failure = passwd_home_with(7, 1, |_, _, _, _| 0).unwrap_err();
        assert_eq!(failure.kind(), io::ErrorKind::NotFound);
        assert_eq!(failure.to_string(), "current user has no home-directory record");
        let failure = larger_home_buffer(usize::MAX).unwrap_err();
        assert_eq!(failure.kind(), io::ErrorKind::Other);
        assert_eq!(failure.to_string(), "user-home record is too large");

        for missing_terminator in [false, true] {
            let failure = passwd_home_with(7, 8, |_, record, buffer, found| {
                *found = core::ptr::from_mut(record);
                if missing_terminator {
                    buffer.fill(b'x');
                    record.pw_dir = buffer.as_mut_ptr().cast();
                }
                0
            })
            .unwrap_err();
            assert_eq!(failure.kind(), io::ErrorKind::InvalidData);
            if missing_terminator {
                assert!(
                    failure
                        .get_ref()
                        .unwrap()
                        .downcast_ref::<std::ffi::FromBytesUntilNulError>()
                        .is_some()
                );
            } else {
                assert_eq!(failure.to_string(), "user home is outside its lookup buffer");
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn git_metadata_account_home_retries_then_copies_owned_bytes() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;

        let mut calls = 0;
        let home = passwd_home_with(7, 4, |_, record, buffer, found| {
            calls += 1;
            if calls == 1 {
                assert_eq!(buffer.len(), 4);
                return libc::ERANGE;
            }
            assert_eq!(buffer.len(), 8);
            buffer[..4].copy_from_slice(&[b'/', 0xff, b'x', 0]);
            record.pw_dir = buffer.as_mut_ptr().cast();
            *found = core::ptr::from_mut(record);
            0
        })
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(home, PathBuf::from(OsString::from_vec(vec![b'/', 0xff, b'x'])));
    }
}
