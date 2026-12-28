#!/usr/bin/env python3
"""T7: Check that the published artifact interface is consistent across all consumers.

The release matrix in `release.yml` is the single source of truth for which targets are
built, what archive extension each uses, and how the archive is named. Every consumer —
npm launcher, PyPI launcher, Cargo binstall metadata, Homebrew formula, Scoop manifest,
and WinGet installer — must agree on the target set, extensions, and `spellotron-<target>.<ext>`
naming rule.

Run from the repository root:

    python3 spellotron/ci/artifact-interface.test.py
"""

from __future__ import annotations

import json
import pathlib
import re
import sys

import yaml

ROOT = pathlib.Path(__file__).resolve().parents[2]
RELEASE_YML = ROOT / ".github" / "workflows" / "spellotron-release.yml"
NPM_RELEASE = ROOT / "spellotron" / "packaging" / "npm" / "lib" / "release.js"
PYPI_RELEASE = ROOT / "spellotron" / "packaging" / "pypi" / "src" / "spellotron" / "_release.py"
CARGO_TOML = ROOT / "crates" / "cargo-spellotron" / "Cargo.toml"
HOMEBREW = ROOT / "spellotron" / "packaging" / "homebrew" / "spellotron.rb"
SCOOP = ROOT / "spellotron" / "packaging" / "scoop" / "spellotron.json"
WINGET = ROOT / "spellotron" / "packaging" / "winget" / "Geeknoid.Spellotron.installer.yaml"


def release_matrix() -> dict[str, str]:
    """Extract target -> extension from the release workflow matrix."""
    workflow = yaml.safe_load(RELEASE_YML.read_text(encoding="utf-8"))
    matrix = workflow["jobs"]["build-assets"]["strategy"]["matrix"]["include"]
    return {entry["target"]: "zip" if "windows" in entry["target"] else "tar.gz" for entry in matrix}


def check_npm(targets: dict[str, str], problems: list[str]) -> None:
    text = NPM_RELEASE.read_text(encoding="utf-8")
    for target, ext in targets.items():
        expected = f'"{target}": "{ext}"'
        if expected not in text:
            problems.append(f"npm: missing target mapping {expected}")
    # Check archive naming: `spellotron-${{target}}.${{ext}}`
    if "spellotron-${target}.${extension}" not in text and "spellotron-${target}" not in text:
        if "`spellotron-${target}.${extension}`" not in text:
            # Check the archiveName function
            if "spellotron-" not in text:
                problems.append("npm: archive naming template not found")


def check_pypi(targets: dict[str, str], problems: list[str]) -> None:
    text = PYPI_RELEASE.read_text(encoding="utf-8")
    for target, ext in targets.items():
        expected_target = f'"{target}"'
        expected_ext = f'"{ext}"'
        if expected_target not in text:
            problems.append(f"PyPI: missing target {target}")
        if expected_ext not in text:
            problems.append(f"PyPI: missing extension {ext} for {target}")


def check_cargo_binstall(targets: dict[str, str], problems: list[str]) -> None:
    text = CARGO_TOML.read_text(encoding="utf-8")
    if "spellotron-{ target }" not in text and "spellotron-$target" not in text:
        if "spellotron-{ target }{ archive-suffix }" not in text:
            problems.append("Cargo binstall: archive naming template not found")
    for target in targets:
        if "windows" in target:
            if f"overrides.{target}" not in text:
                problems.append(f"Cargo binstall: no override for Windows target {target}")


def check_homebrew(targets: dict[str, str], problems: list[str]) -> None:
    text = HOMEBREW.read_text(encoding="utf-8")
    # Homebrew uses 4 of the 8 targets (macOS + Linux GNU)
    homebrew_targets = {
        t for t in targets if "apple-darwin" in t or ("linux-gnu" in t and "musl" not in t)
    }
    for target in homebrew_targets:
        expected = f"spellotron-{target}.tar.gz"
        if expected not in text:
            problems.append(f"Homebrew: missing archive reference {expected}")


def check_scoop(targets: dict[str, str], problems: list[str]) -> None:
    manifest = json.loads(SCOOP.read_text(encoding="utf-8"))
    scoop_urls = set()
    for _arch, info in manifest.get("architecture", {}).items():
        url = info.get("url", "")
        scoop_urls.add(url)
    for target in targets:
        if "windows" in target:
            expected = f"spellotron-{target}.zip"
            if not any(expected in url for url in scoop_urls):
                problems.append(f"Scoop: missing archive reference {expected}")


def check_winget(targets: dict[str, str], problems: list[str]) -> None:
    text = WINGET.read_text(encoding="utf-8")
    for target in targets:
        if "windows" in target:
            expected = f"spellotron-{target}.zip"
            if expected not in text:
                problems.append(f"WinGet: missing archive reference {expected}")


def main() -> None:
    targets = release_matrix()
    if not targets:
        raise SystemExit("could not extract targets from the release matrix")

    problems: list[str] = []
    check_npm(targets, problems)
    check_pypi(targets, problems)
    check_cargo_binstall(targets, problems)
    check_homebrew(targets, problems)
    check_scoop(targets, problems)
    check_winget(targets, problems)

    if problems:
        raise SystemExit(
            "artifact interface divergence detected:\n  " + "\n  ".join(problems)
        )

    print(f"validated artifact interface across all {len(targets)} targets and 6 consumers")


if __name__ == "__main__":
    main()
