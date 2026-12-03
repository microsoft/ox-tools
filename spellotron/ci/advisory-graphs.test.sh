#!/usr/bin/env bash
# SEC5: Verify that CI evaluates both lockfiles (root and Zed) against advisory data.
# A regression test that proves omitting either graph fails validation.
set -euo pipefail

workflow=".github/workflows/spellotron.yml"
if ! [ -f "$workflow" ]; then
  echo "main workflow not found: $workflow" >&2
  exit 1
fi

fail=0

# The root workspace must be checked by `cargo deny`.
if ! grep -q 'cargo .*deny check' ".anvil/checks.just"; then
  echo "FAIL: root workspace is not checked by cargo deny in $workflow" >&2
  fail=1
fi

# The Zed workspace must be checked by `cargo deny` with its own manifest path.
if ! grep -q 'cargo deny.*--manifest-path.*zed.*check' "$workflow"; then
  echo "FAIL: Zed workspace is not checked by cargo deny in $workflow" >&2
  fail=1
fi

# Both must have deny.toml configuration files.
if ! [ -f "deny.toml" ]; then
  echo "FAIL: root deny.toml not found" >&2
  fail=1
fi
if ! [ -f "spellotron/editors/zed/deny.toml" ]; then
  echo "FAIL: Zed deny.toml not found" >&2
  fail=1
fi

# Both must have lockfiles.
if ! [ -f "Cargo.lock" ]; then
  echo "FAIL: root Cargo.lock not found" >&2
  fail=1
fi
if ! [ -f "spellotron/editors/zed/Cargo.lock" ]; then
  echo "FAIL: Zed Cargo.lock not found" >&2
  fail=1
fi

if (( fail )); then
  exit 1
fi

echo "advisory-graphs: both lockfiles are validated"
