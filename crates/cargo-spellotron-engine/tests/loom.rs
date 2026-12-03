// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![cfg(loom)]

#[test]
fn concurrency_models() {
    cargo_spellotron_engine::run_loom_models();
}
