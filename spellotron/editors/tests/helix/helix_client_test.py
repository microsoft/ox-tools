#!/usr/bin/env python3
"""Real-client test for the spellotron language server driven through Helix.

Helix has no headless scripting mode, so this drives the actual ``hx`` binary under a pseudo
terminal and reads back what happened through Helix's own LSP transport log. That log is Helix
reporting the bytes it sent to and received from the server, so an assertion against it is an
assertion about a real editor session, not a mock.

What is checked, all against the real binary named in the "Helix" recipe of
crates/cargo-spellotron/docs/EDITORS.md:

* ``hx --health rust`` lists ``spellotron`` and resolves it to a binary — the recipe's own check.
* Opening the fixture makes Helix start the server, send ``initialize``/``didOpen``, and receive
  ``publishDiagnostics`` for the misspelling, at *information* severity.
* Pressing ``<space>a`` on the word makes Helix send ``textDocument/codeAction`` and the server
  answer with the replace-and-remember quick fixes the page promises.

The one step this cannot make is the last one a person makes by eye: choosing an entry from the
code-action popup and seeing the buffer change. Applying a server edit is covered headlessly by the
Neovim test and the server tests; here it is the single irreducible UI-only step, and it is left
out honestly rather than faked.
"""

from __future__ import annotations

import json
import os
import pty
import re
import shutil
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
TESTS_DIR = os.path.dirname(HERE)


def find_binary(env_name: str, default_name: str) -> str | None:
    configured = os.environ.get(env_name)
    if configured:
        return configured if os.path.isabs(configured) else shutil.which(configured)
    return shutil.which(default_name)


def resolve_runtime(hx: str) -> str | None:
    if os.environ.get("HELIX_RUNTIME"):
        return os.environ["HELIX_RUNTIME"]
    # The release tarball keeps runtime/ next to the binary; packages keep it under lib or share.
    real = os.path.realpath(hx)
    candidates = [
        os.path.join(os.path.dirname(real), "runtime"),
        os.path.join(os.path.dirname(os.path.dirname(real)), "runtime"),
        os.path.join(os.path.dirname(os.path.dirname(real)), "lib", "helix", "runtime"),
        os.path.join(os.path.dirname(os.path.dirname(real)), "share", "helix", "runtime"),
        "/usr/lib/helix/runtime",
        "/usr/share/helix/runtime",
    ]
    for candidate in candidates:
        if os.path.isdir(candidate):
            return candidate
    return None


def fail(message: str, log: str | None = None) -> None:
    print(f"HELIX TEST FAILED: {message}", file=sys.stderr)
    if log:
        print("--- helix log tail ---", file=sys.stderr)
        for line in log.splitlines()[-40:]:
            print(line[:220], file=sys.stderr)
    sys.exit(1)


def make_profile(spellotron: str) -> str:
    work = tempfile.mkdtemp(prefix="helix-spellotron-")
    os.makedirs(f"{work}/config/helix", exist_ok=True)
    os.makedirs(f"{work}/bin", exist_ok=True)
    # The recipe verbatim, so the session tests the configuration the page tells people to write.
    shutil.copy(f"{HERE}/languages.toml", f"{work}/config/helix/languages.toml")
    os.symlink(spellotron, f"{work}/bin/spellotron")
    shutil.copytree(f"{TESTS_DIR}/fixtures/project", f"{work}/project")
    return work


def health_check(hx: str, base_env: dict[str, str], work: str) -> None:
    env = dict(base_env)
    result = subprocess.run(
        [hx, "--health", "rust"],
        env=env,
        capture_output=True,
        text=True,
        timeout=60,
    )
    output = result.stdout + result.stderr
    # Colour is stripped so the check does not depend on a terminal.
    plain = re.sub(r"\x1b\[[0-9;]*m", "", output)
    line = next((ln for ln in plain.splitlines() if "spellotron:" in ln), None)
    if line is None:
        fail("`hx --health rust` did not list the spellotron server:\n" + plain)
    if "spellotron" not in line or "bin/spellotron" not in line:
        fail("`hx --health rust` did not resolve spellotron to the binary: " + line)
    print("HELIX: `hx --health rust` lists ->", line.strip())


def run_session(hx: str, base_env: dict[str, str], work: str) -> str:
    logf = f"{work}/helix.log"
    env = dict(base_env)
    pid, fd = pty.fork()
    if pid == 0:
        os.chdir(f"{work}/project")
        os.execve(hx, [hx, "-vvv", "--log", logf, "src.rs"], env)

    def log_has(predicate) -> bool:
        try:
            with open(logf) as handle:
                return any(predicate(line) for line in handle)
        except FileNotFoundError:
            return False

    def wait_for(predicate, timeout: float, what: str) -> None:
        deadline = time.time() + timeout
        while time.time() < deadline:
            if log_has(predicate):
                return
            time.sleep(0.1)
        _quit(fd, pid)
        log = open(logf).read() if os.path.exists(logf) else ""
        fail(f"timed out waiting for {what}", log)

    wait_for(lambda l: "publishDiagnostics" in l and "wrold" in l, 30, "diagnostics")

    # Move onto `wrold` (column 8, so seven single-character moves) and ask for its code actions.
    os.write(fd, b"7l")
    time.sleep(0.8)
    os.write(fd, b" a")

    wait_for(
        lambda l: "spellotron <-" in l and '"result":[' in l and "Replace with" in l,
        20,
        "the code-action response",
    )

    _quit(fd, pid)
    return open(logf).read()


def _quit(fd: int, pid: int) -> None:
    try:
        os.write(fd, b"\x1b")
        time.sleep(0.2)
        os.write(fd, b":q!\r")
        time.sleep(1.0)
    except OSError:
        pass
    try:
        os.close(fd)
    except OSError:
        pass
    try:
        os.waitpid(pid, 0)
    except ChildProcessError:
        pass


def parse_publish(log: str) -> dict:
    for line in log.splitlines():
        if "spellotron <-" in line and "publishDiagnostics" in line:
            payload = line.split("spellotron <- ", 1)[1]
            try:
                return json.loads(payload)
            except json.JSONDecodeError:
                continue
    return {}


def parse_code_actions(log: str) -> list[str]:
    titles: list[str] = []
    for line in log.splitlines():
        if "spellotron <-" in line and '"result":[' in line:
            payload = line.split("spellotron <- ", 1)[1]
            try:
                message = json.loads(payload)
            except json.JSONDecodeError:
                continue
            result = message.get("result")
            if isinstance(result, list) and result and isinstance(result[0], dict) and "title" in result[0]:
                titles = [action["title"] for action in result]
    return titles


def main() -> None:
    hx = find_binary("HX", "hx")
    if not hx:
        print("helix (hx) not found; set HX to a Helix binary", file=sys.stderr)
        sys.exit(127)
    spellotron = find_binary("SPELLOTRON_BIN", "spellotron")
    if not spellotron:
        print("spellotron not found; set SPELLOTRON_BIN to the binary", file=sys.stderr)
        sys.exit(127)

    runtime = resolve_runtime(hx)
    work = make_profile(spellotron)
    try:
        base_env = dict(os.environ)
        base_env.update(
            XDG_CONFIG_HOME=f"{work}/config",
            XDG_DATA_HOME=f"{work}/data",
            XDG_CACHE_HOME=f"{work}/cache",
            XDG_STATE_HOME=f"{work}/state",
            HOME=f"{work}/home",
            PATH=f"{work}/bin:" + os.environ.get("PATH", ""),
            TERM="xterm-256color",
        )
        if runtime:
            base_env["HELIX_RUNTIME"] = runtime

        health_check(hx, base_env, work)
        log = run_session(hx, base_env, work)

        publish = parse_publish(log)
        diagnostics = publish.get("params", {}).get("diagnostics", [])
        if len(diagnostics) != 1:
            fail(f"expected exactly one diagnostic, got {len(diagnostics)}", log)
        diagnostic = diagnostics[0]
        if "wrold" not in diagnostic.get("message", ""):
            fail("diagnostic did not mention the misspelling: " + str(diagnostic), log)
        # Information severity is 3 in the protocol; anything else would put a typo among errors.
        if diagnostic.get("severity") != 3:
            fail(f"expected information severity (3), got {diagnostic.get('severity')}", log)
        if diagnostic.get("range", {}).get("start", {}).get("character") != 7:
            fail("diagnostic at the wrong column: " + str(diagnostic), log)
        print("HELIX: didOpen produced one information diagnostic for `wrold`")

        titles = parse_code_actions(log)
        required = [
            "Replace with the known correction `world`",
            "Add `wrold` to the project word list",
            "Add `wrold` to my personal word list",
        ]
        for title in required:
            if title not in titles:
                fail(f"missing quick fix {title!r}; offered: {titles}", log)
        print("HELIX: <space>a offered ->", " | ".join(titles))

        print("HELIX TEST PASSED: health, diagnostics, and code actions through a real Helix session")
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
