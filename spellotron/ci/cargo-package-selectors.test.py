#!/usr/bin/env python3
"""Verify that every Cargo ``-p`` value in workflow files names a workspace package."""

import pathlib
import re
import shlex
import sys

import yaml

PACKAGE_NAME = re.compile(r'^\s*name\s*=\s*"([^"]+)"', re.MULTILINE)
SEPARATORS = {"&&", "||", ";", "|", "&", "--"}


def run_scripts(node):
    """Every ``run`` script in a parsed workflow, with YAML folding already applied."""
    if isinstance(node, dict):
        for key, value in node.items():
            if key == "run" and isinstance(value, str):
                yield value
            else:
                yield from run_scripts(value)
    elif isinstance(node, list):
        for item in node:
            yield from run_scripts(item)


def selectors(script):
    """Every package a ``cargo`` command in ``script`` selects with ``-p`` or ``--package``."""
    found = []
    for line in script.replace("\\\n", " ").splitlines():
        try:
            tokens = shlex.split(line, comments=True)
        except ValueError:
            tokens = line.split()
        in_cargo = False
        for index, token in enumerate(tokens):
            if token in SEPARATORS:
                in_cargo = False
            elif token == "cargo":
                in_cargo = True
            elif in_cargo and token in ("-p", "--package") and index + 1 < len(tokens):
                found.append(tokens[index + 1])
            elif in_cargo and token.startswith("--package="):
                found.append(token.removeprefix("--package="))
            elif in_cargo and token.startswith("-p") and len(token) > 2:
                found.append(token[2:])
    return found


# Every selector counts, including those on folded continuation lines and after the first.
assert selectors(yaml.safe_load("run: >-\n  cargo test --locked\n  -p one -p two\n  -p three\n")["run"]) == [
    "one",
    "two",
    "three",
]
assert selectors("cargo build \\\n  --package=one -ptwo -- -p arg && echo -p ignored") == ["one", "two"]
assert selectors("cargo test\n-p separate-command\n# cargo test -p comment") == []

root = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else pathlib.Path(".")

# Collect workspace package names from Cargo.toml files under crates/.
packages: set[str] = set()
for manifest in (root / "crates").rglob("Cargo.toml"):
    text = manifest.read_text(encoding="utf-8")
    match = PACKAGE_NAME.search(text)
    if match:
        packages.add(match.group(1))

if not packages:
    raise SystemExit("no workspace packages found — check the repository root")

failures: list[str] = []
checked = 0
for path in sorted((root / ".github").rglob("*.yml")):
    for script in run_scripts(yaml.safe_load(path.read_text(encoding="utf-8"))):
        for spec in selectors(script):
            checked += 1
            if spec.startswith("$") or spec.startswith("{"):
                continue
            if spec not in packages:
                failures.append(f"{path}: -p {spec} does not name a workspace package (known: {', '.join(sorted(packages))})")

if failures:
    raise SystemExit("\n".join(failures))
if not checked:
    raise SystemExit("no Cargo package selectors were found; the workflow parser is broken")
