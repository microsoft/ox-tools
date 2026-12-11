// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Publishes this build-script image under a private helper name on same-host builds.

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
        // Windows cannot overwrite an identical image while another process is executing it.
        let image = fs::read(&executable)?;
        if !fs::read(&destination).is_ok_and(|existing| existing == image) {
            let _copied = fs::copy(&executable, &destination)?;
        }
        println!("cargo::rustc-env=CARGO_GAMMA_BUILT_HELPER={}", destination.display());
    }
    Ok(())
}
