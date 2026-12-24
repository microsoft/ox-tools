# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

set windows-shell := ["pwsh.exe", "-NoLogo", "-NoProfile", "-NonInteractive", "-Command"]

_default:
    @just --list

# >>> anvil-managed: anvil-imports
import '.anvil/anvil.just'
# <<< anvil-managed: anvil-imports

[env('ENABLE_UPSTREAM_TESTS', '1')]
aprz-test-upstream:
    cargo test -p cargo-aprz-backend --test upstream_smoke -- --nocapture

[env('ENABLE_AZURE_TESTS', '1')]
aprz-test-azure:
    cargo test -p cargo-aprz-backend --test azure_integration -- --nocapture
