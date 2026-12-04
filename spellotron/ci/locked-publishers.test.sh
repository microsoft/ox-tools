#!/usr/bin/env bash
# Workflow security test for SEC2: credential-bearing steps must never use dynamic
# package resolution (`npx --yes`). Publisher CLIs must be installed from a reviewed
# lockfile before credentials are exposed.
set -euo pipefail

fail=0

# Check that the release workflow has no `npx --yes` in any step that also carries
# a marketplace credential (VSCE_PAT or OVSX_PAT).
workflow=".github/workflows/spellotron-release.yml"
if ! [ -f "$workflow" ]; then
  echo "release workflow not found: $workflow" >&2
  exit 1
fi

# Parse the workflow for steps that use `npx --yes` — there should be none, since
# all publisher CLIs are now locked in the VS Code extension's package-lock.json.
if grep -n 'npx --yes' "$workflow" >/dev/null 2>&1; then
  echo "FAIL: $workflow still uses dynamic 'npx --yes' package resolution" >&2
  grep -n 'npx --yes' "$workflow" >&2
  fail=1
fi

# Verify that @vscode/vsce and ovsx are in the VS Code extension's devDependencies.
pkg="spellotron/editors/vscode/package.json"
if ! [ -f "$pkg" ]; then
  echo "VS Code package.json not found: $pkg" >&2
  exit 1
fi

for tool in '@vscode/vsce' 'ovsx'; do
  if ! grep -q "\"$tool\"" "$pkg"; then
    echo "FAIL: $tool is not declared in $pkg devDependencies" >&2
    fail=1
  fi
done

# Verify that a lockfile exists and contains both tools.
lock="spellotron/editors/vscode/package-lock.json"
if ! [ -f "$lock" ]; then
  echo "FAIL: lockfile not found: $lock" >&2
  fail=1
else
  for tool in '@vscode/vsce' 'ovsx'; do
    if ! grep -q "\"$tool\"" "$lock" 2>/dev/null; then
      echo "FAIL: $tool is not locked in $lock" >&2
      fail=1
    fi
  done
fi

if (( fail )); then
  exit 1
fi

echo "locked-publishers: all checks passed"
