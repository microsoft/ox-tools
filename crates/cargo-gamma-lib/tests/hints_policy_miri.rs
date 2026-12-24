// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(all(miri, feature = "internals"))]

#[test]
fn cleanup_policy_preserves_live_identities_and_removes_proven_stale_hints() {
    cargo_gamma_lib::internals::discover::acceptance::run_hints_cleanup_policy_tests();
}
