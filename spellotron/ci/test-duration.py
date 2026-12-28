#!/usr/bin/env python3
"""Publish and enforce the CI test-tier duration budget."""

from __future__ import annotations

import os
import sys
import xml.etree.ElementTree as ET
from pathlib import Path


def seconds(element: ET.Element) -> float:
    try:
        return float(element.get("time", "0"))
    except ValueError:
        return 0.0


def attempt_seconds(case: ET.Element) -> float:
    # cargo-nextest 0.9.136 records a flaky test's successful final attempt on
    # <testcase time="..."> and earlier attempts as <flakyFailure> children. For
    # a test that exhausts its retries, the first attempt is on <testcase> and
    # later attempts are <rerunFailure> children. This was verified with local
    # three-attempt runs whose durations were all distinct.
    # Taking the maximum keeps a slow failed attempt from being hidden by a fast
    # successful retry, and remains correct if nextest later reports only one attempt.
    return max(
        [seconds(case)]
        + [
            seconds(attempt)
            for tag in ("flakyFailure", "rerunFailure")
            for attempt in case.findall(tag)
        ]
    )


def main() -> int:
    if len(sys.argv) != 4:
        print(
            "usage: test-duration.py REPORT TOTAL_BUDGET_SECONDS TEST_BUDGET_SECONDS",
            file=sys.stderr,
        )
        return 2

    report = Path(sys.argv[1])
    total_budget = float(sys.argv[2])
    test_budget = float(sys.argv[3])
    if not report.is_file():
        print(f"JUnit report does not exist: {report}", file=sys.stderr)
        return 2

    root = ET.parse(report).getroot()
    cases = [
        (attempt_seconds(case), case.get("classname", ""), case.get("name", "unknown"))
        for case in root.iter("testcase")
    ]
    total = seconds(root)
    if total == 0:
        total = sum(duration for duration, _, _ in cases)
    slowest = sorted(cases, reverse=True)[:20]

    lines = [
        "### Test duration",
        "",
        f"- Total: **{total:.3f}s** (budget: {total_budget:.0f}s)",
        f"- Tests: **{len(cases)}**",
        "",
        "| Test | Duration |",
        "|---|---:|",
    ]
    lines.extend(
        f"| `{classname}::{name}` | {duration:.3f}s |"
        for duration, classname, name in slowest
    )
    output = "\n".join(lines) + "\n"
    print(output, end="")

    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as destination:
            destination.write(output)

    overlong = [
        (duration, classname, name)
        for duration, classname, name in cases
        if duration > test_budget
    ]
    if total > total_budget:
        print(
            f"test tier took {total:.3f}s, exceeding its {total_budget:.0f}s budget",
            file=sys.stderr,
        )
    for duration, classname, name in overlong:
        print(
            f"{classname}::{name} took {duration:.3f}s, exceeding the "
            f"{test_budget:.0f}s per-test budget",
            file=sys.stderr,
        )
    return int(total > total_budget or bool(overlong))


if __name__ == "__main__":
    raise SystemExit(main())
