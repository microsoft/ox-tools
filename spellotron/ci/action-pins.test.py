#!/usr/bin/env python3
"""Fail when a Spellotron workflow or the Action references an action by a mutable revision.

Every `uses:` reference, whether a step key (`uses:`) or the first key of a list item
(`- uses:`), must name a full 40-character commit SHA. Local references (`./...`) and
`docker://` images are exempt.

Run from the repository root, or pass an alternative root as the first argument:

    python3 spellotron/ci/action-pins.test.py [ROOT]
"""

import pathlib
import re
import sys

REFERENCE_RE = re.compile(r"^\s*(?:-\s+)?uses:\s*([^#\s]+)(?:\s+#.*)?$")
SHA_RE = re.compile(r"^[0-9a-f]{40}$")
WORKFLOW_GLOBS = ("spellotron*.yml", "publish-gh-release.yml")


def scanned_paths(root: pathlib.Path) -> list[pathlib.Path]:
    action = root / "spellotron" / "action" / "action.yml"
    paths = [action] if action.exists() else []
    workflows = root / ".github" / "workflows"
    for pattern in WORKFLOW_GLOBS:
        paths.extend(sorted(workflows.glob(pattern)))
    return paths


def check_pins(root: pathlib.Path) -> list[str]:
    failures = []
    for path in scanned_paths(root):
        for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
            match = REFERENCE_RE.match(line)
            if not match:
                continue
            reference = match.group(1).strip("'\"")
            if reference.startswith(("./", "docker://")):
                continue
            _, separator, revision = reference.rpartition("@")
            if not separator or not SHA_RE.fullmatch(revision):
                failures.append(f"{path}:{number}: action is not pinned to a full commit SHA: {reference}")
    return failures


if __name__ == "__main__":
    root = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else pathlib.Path(".")
    if not scanned_paths(root):
        raise SystemExit(f"no workflows or action found under {root}")
    failures = check_pins(root)
    if failures:
        raise SystemExit("\n".join(failures))
