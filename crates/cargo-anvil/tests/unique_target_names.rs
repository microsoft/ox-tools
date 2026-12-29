// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! In-memory contract for the generated unique-target-names gate.

#[path = "../examples/support/memory.rs"]
mod memory;

use cargo_anvil::{Catalog, UpdateOptions, update};
use memory::MemoryRepository;

#[test]
#[cfg_attr(
    miri,
    ignore = "full-catalog generation and hashing are expensive to interpret; focused engine behavior is covered by Miri-enabled memory tests"
)]
fn emitted_gate_is_unscoped_and_validates_registered_tools() {
    let mut io = MemoryRepository::default();
    io.insert(
        "Cargo.toml",
        "[workspace]\nresolver = \"3\"\nmembers = [\"crates/alpha\", \"crates/beta\"]\n\
         \n[workspace.package]\nrust-version = \"1.95\"\n",
    );
    for name in ["alpha", "beta"] {
        io.insert(
            &format!("crates/{name}/Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\nrust-version.workspace = true\n"),
        );
        io.insert(&format!("crates/{name}/src/lib.rs"), "");
    }

    update(&Catalog::anvil(), &UpdateOptions::default(), &mut io).unwrap();

    let checks = &io.files[".anvil/checks.just"];
    let groups = &io.files[".anvil/groups.just"];
    let setup = &io.files[".anvil/setup.just"];

    assert!(
        checks.contains(
            "anvil-unique-target-names: anvil-unique-target-names-validate-prereqs\n    \
             cargo {{ anvil_stable_toolchain_arg }} unique-target-names"
        ),
        "{checks}"
    );
    assert!(
        !checks
            .lines()
            .find(|line| line.starts_with("anvil-unique-target-names:"))
            .unwrap()
            .contains("anvil-impact"),
        "{checks}"
    );
    assert!(
        groups.contains("anvil-pr-fast: anvil-pr-fast-validate-prereqs \\\n    anvil-unique-target-names"),
        "{groups}"
    );
    assert!(
        setup.contains(
            "anvil-unique-target-names-setup installer=\"install\": \
             (anvil-tool-cargo-unique-target-names-install installer) \
             (anvil-tool-cargo-each-install installer)"
        ),
        "{setup}"
    );
    assert!(
        setup.contains(
            "anvil-unique-target-names-validate-prereqs: \
             anvil-tool-cargo-unique-target-names-validate-prereqs \
             anvil-tool-rustc-validate-prereqs anvil-tool-cargo-each-validate-prereqs"
        ),
        "{setup}"
    );
    assert!(setup.contains("cargo_unique_target_names_version := \"0.1.0\""), "{setup}");
}
