#!/usr/bin/env python3

import argparse
import json
import pathlib
import subprocess


def run(*arguments: str, capture: bool = False) -> str:
    result = subprocess.run(
        arguments,
        check=True,
        text=True,
        stdout=subprocess.PIPE if capture else None,
    )
    return result.stdout if capture else ""


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--allow-dirty", action="store_true")
    arguments = parser.parse_args()

    metadata = json.loads(run("cargo", "metadata", "--format-version", "1", "--locked", "--no-deps", capture=True))
    members = set(metadata["workspace_members"])
    selected = [
        package["name"]
        for package in metadata["packages"]
        if package["id"] in members
        and package["name"].startswith("cargo-spellotron")
        and package["publish"] != []
    ]
    command = ["cargo", "package", "--locked"]
    for name in selected:
        command.extend(["-p", name])
    if arguments.allow_dirty:
        command.append("--allow-dirty")
    run(*command)


if __name__ == "__main__":
    main()
