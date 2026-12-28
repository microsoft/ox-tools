#!/usr/bin/env python3
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
"""Run the published pre-commit hooks the way pre-commit runs them.

pre-commit runs a `language: system` hook by splitting its `entry`, appending the hook's `args`,
and appending the staged file names that pass the hook's `types` filter. This does the same against
a scratch repository, with the `spellotron` binary given as the only argument first on the PATH.
"""

import os
import pathlib
import shlex
import shutil
import subprocess
import sys
import tempfile

import yaml

ROOT = pathlib.Path(__file__).resolve().parents[2]
CLEAN = "// A comment with nothing wrong in it.\n"
DIRTY = "// A paramter in an enviroment.\n"
# Named like an option, so the hooks must stop option parsing before the file names.
DIRTY_NAME = "--dirty.rs"


def fail(message: str) -> None:
    raise SystemExit(f"pre-commit hook test: {message}")


def staged_text_files(repo: pathlib.Path) -> list[str]:
    names = subprocess.run(
        ["git", "diff", "--cached", "--name-only", "-z"],
        cwd=repo, check=True, capture_output=True,
    ).stdout.decode().split("\0")
    # pre-commit's `types: [text]` is identify's test: no NUL byte in the first kilobyte.
    return sorted(n for n in names if n and b"\0" not in (repo / n).read_bytes()[:1024])


def run_hook(hook: dict, repo: pathlib.Path, path: str) -> subprocess.CompletedProcess:
    command = shlex.split(hook["entry"]) + list(hook.get("args", []))
    resolved = shutil.which(command[0], path=path)
    if resolved is None:
        fail(f"{command[0]!r} is not on the PATH the hook runs with")
    files = staged_text_files(repo) if hook["pass_filenames"] else []
    return subprocess.run(
        [resolved, *command[1:], *files], cwd=repo, capture_output=True, text=True,
        env=dict(os.environ, PATH=path),
    )


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: pre-commit-hook.test.py SPELLOTRON_BINARY")
    binary = pathlib.Path(sys.argv[1]).resolve()
    hooks = {h["id"]: h for h in yaml.safe_load((ROOT / ".pre-commit-hooks.yaml").read_text())}
    for hook_id, entry in (("spellotron", "spellotron check"), ("spellotron-fix", "spellotron fix")):
        hook = hooks.get(hook_id) or fail(f"hook {hook_id!r} is not published")
        if (hook.get("entry"), hook.get("language"), hook.get("pass_filenames")) != (
            entry, "system", True,
        ):
            fail(f"hook {hook_id!r} no longer runs {entry!r} on the staged files")
        if hook.get("types") != ["text"]:
            fail(f"hook {hook_id!r} filters on {hook.get('types')!r} rather than text files")
        if hook.get("args") != ["--"]:
            fail(f"hook {hook_id!r} does not end its options with '--' before the file names")

    with tempfile.TemporaryDirectory() as scratch:
        scratch = pathlib.Path(scratch)
        bin_dir = scratch / "bin"
        bin_dir.mkdir()
        shutil.copy2(binary, bin_dir / binary.name)
        path = os.pathsep.join([str(bin_dir), os.environ.get("PATH", "")])
        repo = scratch / "repo"
        repo.mkdir()
        subprocess.run(["git", "init", "--quiet"], cwd=repo, check=True)
        (repo / "clean.rs").write_text(CLEAN)
        (repo / DIRTY_NAME).write_text(DIRTY)
        (repo / "image.bin").write_bytes(b"\0paramter\0")

        subprocess.run(["git", "add", "clean.rs", "image.bin"], cwd=repo, check=True)
        if staged_text_files(repo) != ["clean.rs"]:
            fail("the text filter did not leave only the clean file")
        result = run_hook(hooks["spellotron"], repo, path)
        if result.returncode != 0:
            fail(f"a clean commit was rejected:\n{result.stdout}{result.stderr}")

        subprocess.run(["git", "add", "--", DIRTY_NAME], cwd=repo, check=True)
        result = run_hook(hooks["spellotron"], repo, path)
        if result.returncode == 0 or "paramter" not in result.stdout + result.stderr:
            fail(f"a staged misspelling was not reported:\n{result.stdout}{result.stderr}")

        run_hook(hooks["spellotron-fix"], repo, path)
        fixed = (repo / DIRTY_NAME).read_text()
        if "paramter" in fixed or "enviroment" in fixed:
            fail(f"the fix hook left the misspellings in place: {fixed!r}")
        result = run_hook(hooks["spellotron"], repo, path)
        if result.returncode != 0:
            fail(f"the corrected commit was rejected:\n{result.stdout}{result.stderr}")

    print("pre-commit hooks: check passes clean files, rejects misspellings, and fix corrects them")


if __name__ == "__main__":
    main()
