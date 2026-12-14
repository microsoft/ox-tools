// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Tries to publish this build-script image under a private helper name on same-host builds.

use std::path::PathBuf;
use std::{env, fs, io};

#[path = "tests/support/gamma-helper.rs"]
mod helper;
#[path = "tests/support/helper_target.rs"]
mod helper_target;

fn main() -> io::Result<()> {
    let executable = env::current_exe()?;
    let name = helper_target::helper_name();
    if executable.file_name().is_some_and(|file| file == name.as_str()) {
        helper::main();
    }

    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=tests/support/gamma-helper.rs");
    println!("cargo::rerun-if-changed=tests/support/helper_target.rs");

    let host = env::var_os("HOST").expect("Cargo provides the build-script host");
    let target = env::var_os("TARGET").expect("Cargo provides the build-script target");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo provides the build-script output directory"));
    if let Some(destination) = helper_target::bound_helper_path(&host, &target, &out) {
        helper_target::publish_bound_helper(
            &executable,
            &destination,
            |path| fs::read(path),
            |source, destination| fs::copy(source, destination),
            |line| println!("{line}"),
        );
    }
    Ok(())
}
