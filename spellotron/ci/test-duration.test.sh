#!/usr/bin/env bash
set -euo pipefail

root=$(mktemp -d "${TMPDIR:-/tmp}/spellotron-duration.XXXXXXXX")
trap 'rm -rf "$root"' EXIT
report="$root/junit.xml"

cat >"$report" <<'XML'
<testsuites tests="3" time="3.5">
  <testsuite name="suite" tests="3" time="3.5">
    <testcase classname="crate::module" name="fast" time="0.5"/>
    <testcase classname="crate::module" name="slow" time="0.2">
      <flakyFailure time="3.0" message="slow failed attempt"/>
      <flakyFailure time="1.0" message="faster failed attempt"/>
    </testcase>
    <testcase classname="crate::module" name="failed" time="0.4">
      <failure message="first failed attempt"/>
      <rerunFailure time="4.0" message="slow retried failure"/>
      <rerunFailure time="0.1" message="fast retried failure"/>
    </testcase>
  </testsuite>
</testsuites>
XML

output=$(python3 spellotron/ci/test-duration.py "$report" 4 4)
grep -F 'Total: **3.500s** (budget: 4s)' <<<"$output"
grep -F '`crate::module::slow` | 3.000s' <<<"$output"
grep -F '`crate::module::failed` | 4.000s' <<<"$output"

if python3 spellotron/ci/test-duration.py "$report" 3 4; then
    echo "the total budget should have failed" >&2
    exit 1
fi

if python3 spellotron/ci/test-duration.py "$report" 4 3; then
    echo "the per-test budget should have failed" >&2
    exit 1
fi
