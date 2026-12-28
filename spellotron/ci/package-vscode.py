#!/usr/bin/env python3

"""Validate the publishable VS Code extension for `spellotron`.

The extension is packaged with `@vscode/vsce`, which reads `package.json` and
`.vscodeignore`. This script does not need a marketplace: it checks that the
manifest names the extension `spellotron` and is publish-ready, that the ignore
list ships the compiled output and the bundled language client while leaving the
TypeScript sources out, and — when handed a built `.vsix` — that the artifact is
a well-formed package that names `spellotron` and carries the runtime it needs.

    python3 spellotron/ci/package-vscode.py                 # validate the manifest
    python3 spellotron/ci/package-vscode.py --vsix file.vsix  # also validate a build
"""

from __future__ import annotations

import argparse
import json
import pathlib
import re
import xml.etree.ElementTree as ElementTree
import zipfile

ROOT = pathlib.Path(__file__).resolve().parents[2]
VSCODE = ROOT / "spellotron" / "editors" / "vscode"


def validate_manifest() -> list[str]:
    problems: list[str] = []
    manifest = json.loads((VSCODE / "package.json").read_text(encoding="utf-8"))

    if manifest.get("name") != "spellotron":
        problems.append(f"extension name is {manifest.get('name')!r}, not 'spellotron'")
    if manifest.get("displayName") != "spellotron":
        problems.append(f"extension displayName is {manifest.get('displayName')!r}, not 'spellotron'")
    if not manifest.get("publisher"):
        problems.append("package.json declares no publisher, which vsce requires")
    if not manifest.get("version"):
        problems.append("package.json declares no version")
    if manifest.get("license") != "MIT":
        problems.append(f"extension license is {manifest.get('license')!r}, not 'MIT'")
    if "vscode" not in manifest.get("engines", {}):
        problems.append("package.json declares no vscode engine range")
    if not manifest.get("categories"):
        problems.append("package.json declares no marketplace categories")
    if not manifest.get("repository"):
        problems.append("package.json declares no repository, which the marketplace shows")

    main = manifest.get("main", "")
    if main:
        entry = VSCODE / main.lstrip("./")
        if not entry.exists():
            problems.append(f"the extension entry point {main!r} has not been compiled ({entry})")

    scripts = manifest.get("scripts", {})
    if "vscode:prepublish" not in scripts:
        problems.append("package.json has no vscode:prepublish script, so vsce would package stale output")
    if "package" not in scripts:
        problems.append("package.json has no `package` script for building the .vsix")

    return problems


def validate_vscodeignore() -> list[str]:
    problems: list[str] = []
    ignore_path = VSCODE / ".vscodeignore"
    if not ignore_path.exists():
        return ["the extension has no .vscodeignore, so vsce would ship its sources"]
    patterns = {
        line.strip()
        for line in ignore_path.read_text(encoding="utf-8").splitlines()
        if line.strip() and not line.startswith("#")
    }
    # The client is shipped unbundled, so node_modules must NOT be ignored, and the
    # TypeScript sources and sourcemaps must be.
    if "node_modules/**" in patterns or "node_modules" in patterns:
        problems.append(".vscodeignore excludes node_modules, but the unbundled client needs it")
    for required in ("src/**", "**/*.ts", "**/*.map", ".vscode-test*/**"):
        if required not in patterns:
            problems.append(f".vscodeignore does not exclude {required}, so vsce would ship it")
    return problems


def validate_vsix(vsix: pathlib.Path) -> list[str]:
    problems: list[str] = []
    if not zipfile.is_zipfile(vsix):
        return [f"{vsix} is not a valid .vsix (zip) package"]

    with zipfile.ZipFile(vsix) as package:
        names = package.namelist()
        if "extension.vsixmanifest" not in names:
            problems.append("the .vsix has no extension.vsixmanifest")
        else:
            manifest = package.read("extension.vsixmanifest").decode("utf-8")
            identity = re.search(r"<Identity[^>]*\bId=\"([^\"]+)\"", manifest)
            if identity is None or identity.group(1) != "spellotron":
                problems.append("the .vsix manifest does not name the extension 'spellotron'")
            try:
                ElementTree.fromstring(manifest)
            except ElementTree.ParseError as error:
                problems.append(f"the .vsix manifest is not well-formed XML: {error}")

        if not any(name.endswith("extension/out/extension.js") or name == "extension/out/extension.js" for name in names):
            problems.append("the .vsix does not contain the compiled extension entry point")
        if not any("extension/node_modules/vscode-languageclient/" in name for name in names):
            problems.append("the .vsix does not bundle the vscode-languageclient runtime")
        if any(name.endswith(".ts") for name in names):
            problems.append("the .vsix ships TypeScript sources it should have excluded")
        if any(part.startswith(".vscode-test") for name in names for part in pathlib.PurePosixPath(name).parts):
            problems.append("the .vsix ships editor-test downloads or scratch workspaces")

    return problems


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--vsix")
    arguments = parser.parse_args()

    problems = validate_manifest() + validate_vscodeignore()
    if arguments.vsix:
        problems += validate_vsix(pathlib.Path(arguments.vsix))

    if problems:
        raise SystemExit("VS Code packaging validation failed:\n  " + "\n  ".join(problems))

    where = f" and {arguments.vsix}" if arguments.vsix else ""
    print(f"validated the spellotron VS Code extension manifest{where}")


if __name__ == "__main__":
    main()
