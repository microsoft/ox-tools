#!/usr/bin/env python3
"""Check that the editor-guide code blocks match the fixtures the client tests actually run.

The "As a task" and "As a language server" sections of crates/cargo-spellotron/docs/EDITORS.md tell
people to paste a `tasks.json` and a `settings.json`. The VS Code problem-matcher test and the
Generic LSP Client test run byte-for-byte those same JSON documents, kept as fixtures next to this
script. If the page and a fixture disagree, one of them is wrong and a reader would be misled, so
this fails.

    python3 spellotron/editors/tests/check_docs_sync.py
"""

from __future__ import annotations

import json
import pathlib
import re
import sys

HERE = pathlib.Path(__file__).resolve().parent
REPO = HERE.parents[2]
EDITORS = REPO / "crates" / "cargo-spellotron" / "docs" / "EDITORS.md"


def block_after(heading: str, fence: str, text: str) -> str:
    """Return the first fenced block of the given language after a heading."""
    start = text.index(heading)
    pattern = re.compile(rf"```{fence}\n(.*?)```", re.DOTALL)
    match = pattern.search(text, start)
    if match is None:
        raise SystemExit(f"no ```{fence} block found after {heading!r}")
    return match.group(1)


def main() -> None:
    text = EDITORS.read_text(encoding="utf-8")
    problems: list[str] = []

    checks = [
        ("### As a task", "json", HERE / "fixtures" / "tasks.json"),
        ("### As a language server", "json", HERE / "fixtures" / "glspc-settings.json"),
    ]

    for heading, fence, fixture in checks:
        documented = json.loads(block_after(heading, fence, text))
        expected = json.loads(fixture.read_text(encoding="utf-8"))
        if documented != expected:
            problems.append(
                f"the {fence} block under {heading!r} does not match {fixture.relative_to(REPO)}:\n"
                f"  documented: {json.dumps(documented, sort_keys=True)}\n"
                f"  fixture:    {json.dumps(expected, sort_keys=True)}"
            )

    if problems:
        raise SystemExit("EDITORS.md is out of sync with the tested fixtures:\n" + "\n".join(problems))

    print("EDITORS.md task and Generic LSP Client blocks match the tested fixtures")


if __name__ == "__main__":
    main()
