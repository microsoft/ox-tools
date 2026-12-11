// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

pub fn helper_name() -> String {
    format!("gamma-helper-7{}", std::env::consts::EXE_SUFFIX)
}

pub fn bound_helper_path(host: &OsStr, target: &OsStr, out: &Path) -> Option<PathBuf> {
    (host == target).then(|| out.join(helper_name()))
}
