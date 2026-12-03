#!/usr/bin/env python3

"""Validate the Zed extension for `spellotron` and prepare its submission.

Zed has no registry to publish to directly: an extension reaches users through a
pull request against zed-industries/extensions that adds it to `extensions.toml`.
So the release path cannot "publish"; what it can do is build and validate the
artifact and generate the exact `extensions.toml` entry the submission needs.

This script checks that `extension.toml` names the extension `spellotron` and is
well formed, that the crate builds a `cdylib` for the WebAssembly target Zed
loads, and — with `--emit-submission` — writes the submission entry.

    python3 spellotron/ci/package-zed.py
    python3 spellotron/ci/package-zed.py --emit-submission zed-extensions-entry.toml
"""

from __future__ import annotations

import argparse
import pathlib
import tomllib

ROOT = pathlib.Path(__file__).resolve().parents[2]
ZED = ROOT / "spellotron" / "editors" / "zed"


def load(path: pathlib.Path) -> dict:
    with path.open("rb") as handle:
        return tomllib.load(handle)


def validate() -> tuple[dict, dict, list[str]]:
    problems: list[str] = []

    extension = load(ZED / "extension.toml")
    if extension.get("id") != "spellotron":
        problems.append(f"extension id is {extension.get('id')!r}, not 'spellotron'")
    if extension.get("name") != "spellotron":
        problems.append(f"extension name is {extension.get('name')!r}, not 'spellotron'")
    if not extension.get("version"):
        problems.append("extension.toml declares no version")
    if extension.get("schema_version") is None:
        problems.append("extension.toml declares no schema_version")
    if not extension.get("repository"):
        problems.append("extension.toml declares no repository, which the registry requires")
    servers = extension.get("language_servers", {})
    if "spellotron" not in servers:
        problems.append("extension.toml declares no [language_servers.spellotron]")

    cargo = load(ZED / "Cargo.toml")
    lib = cargo.get("lib", {})
    if "cdylib" not in lib.get("crate-type", []):
        problems.append("the Zed crate does not build a cdylib, which Zed loads as WebAssembly")
    if not cargo.get("dependencies", {}).get("zed_extension_api"):
        problems.append("the Zed crate does not depend on zed_extension_api")

    return extension, cargo, problems


def submission_entry(extension: dict) -> str:
    version = extension["version"]
    return (
        "# Append this block to extensions.toml in a pull request against\n"
        "# https://github.com/zed-industries/extensions, adding this repository as a\n"
        "# submodule under extensions/spellotron. Zed has no direct publish API.\n"
        '[spellotron]\n'
        f'submodule = "extensions/spellotron"\n'
        f'version = "{version}"\n'
    )


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--emit-submission")
    arguments = parser.parse_args()

    extension, _cargo, problems = validate()
    if problems:
        raise SystemExit("Zed packaging validation failed:\n  " + "\n  ".join(problems))

    if arguments.emit_submission:
        pathlib.Path(arguments.emit_submission).write_text(submission_entry(extension), encoding="utf-8")
        print(f"validated the spellotron Zed extension and wrote {arguments.emit_submission}")
    else:
        print("validated the spellotron Zed extension")


if __name__ == "__main__":
    main()
