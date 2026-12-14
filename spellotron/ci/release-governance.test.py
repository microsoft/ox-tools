#!/usr/bin/env python3
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Validate the governance controls of the Spellotron release workflows.

Reads `.github/workflows/spellotron-release.yml` and the host
`.github/workflows/publish-gh-release.yml` and fails when any workflow-side
control documented in `spellotron/DISTRIBUTION.md`
is missing. External controls (environment reviewers, tag rules, immutable
releases, secret scoping) cannot be read from the repository and are
documented there instead.

    python3 spellotron/ci/release-governance.test.py [ROOT]

ROOT defaults to the repository containing this script; fixture tests pass a
directory holding modified copies of the files read here.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

try:
    import yaml
except ImportError:
    print("pyyaml is required: pip install pyyaml", file=sys.stderr)
    sys.exit(1)

RELEASE_WORKFLOW = ".github/workflows/spellotron-release.yml"
HOST_WORKFLOW = ".github/workflows/publish-gh-release.yml"
CARGO_CONFIG = ".cargo/config.toml"
CARGO_MANIFEST = "Cargo.toml"
GOVERNANCE_DOC = "spellotron/DISTRIBUTION.md"

ENVIRONMENT = "release"
TAG_GUARD = "startsWith(inputs.tag, 'cargo-spellotron-v')"
SPELLOTRON_TAG = "cargo-spellotron-v"

BUILD_JOB = "build-assets"
ATTEST_JOB = "attest-assets"
VERIFY_JOB = "verify-action"
PUBLISH_JOB = "publish-release"
CHANNEL_JOBS = ("publish-pypi", "publish-npm", "publish-vscode", "prepare-zed", "publish-container")
RELEASE_JOBS = (BUILD_JOB, ATTEST_JOB, VERIFY_JOB, "package-vscode", PUBLISH_JOB, *CHANNEL_JOBS)
GATED_RELEASE_JOBS = (ATTEST_JOB, PUBLISH_JOB, *CHANNEL_JOBS)
# The launcher each of these publishes verifies downloads against archive digests embedded at
# publish time, so the job must take them from attestation-verified archives.
LAUNCHER_JOBS = {"publish-pypi": "package-pypi.py", "publish-npm": "package-npm.py"}

HOST_DRAFT_JOB = "create-spellotron-release"
HOST_CALL_JOB = "spellotron-distribution"
HOST_JOBS = ("create-release", HOST_DRAFT_JOB, HOST_CALL_JOB)
ARK_RELEASE = re.compile(
    r"\bcargo[ \t]+(?:ark[ \t]+|run[ \t]+"
    r"(?:(?!--[ \t])\S+[ \t]+)*--package[ \t]+cargo-ark[ \t]+"
    r"(?:(?!--[ \t])\S+[ \t]+)*--[ \t]+)publish-github-release(?=\s|$)"
)

SECRET_REFERENCE = re.compile(r"secrets\.([A-Za-z_][A-Za-z0-9_]*)")
COMPILE_COMMAND = re.compile(r"\b(?:cargo|rustc|cross)\b(?!-)|\bnpm\s+run\b")
SECRET_ARGUMENT = re.compile(r"--(?:pat|token)(?:=|\s+)\S*(?:\$|secrets\.)")
REGISTRY_TOKEN = re.compile(r"\b(?:NODE_AUTH_TOKEN|NPM_TOKEN)\b")


def strings(value: object) -> list[str]:
    """Every string anywhere inside a parsed YAML value."""
    if isinstance(value, str):
        return [value]
    if isinstance(value, dict):
        return [text for key, item in value.items() for text in strings(key) + strings(item)]
    if isinstance(value, list):
        return [text for item in value for text in strings(item)]
    return []


def runs(job: dict) -> list[str]:
    return [step["run"] for step in steps(job) if isinstance(step.get("run"), str)]


def steps(job: dict) -> list[dict]:
    return [step for step in job.get("steps", []) or [] if isinstance(step, dict)]


def needs(job: dict) -> list[str]:
    value = job.get("needs", [])
    return [value] if isinstance(value, str) else list(value or [])


def ancestors(jobs: dict, name: str) -> set[str]:
    seen: set[str] = set()
    pending = needs(jobs.get(name, {}))
    while pending:
        current = pending.pop()
        if current not in seen:
            seen.add(current)
            pending.extend(needs(jobs.get(current, {})))
    return seen


def permissions(job: dict) -> dict:
    value = job.get("permissions", {})
    return value if isinstance(value, dict) else {}


def writes(job: dict) -> bool:
    return any(level == "write" for level in permissions(job).values())


def oidc(job: dict) -> bool:
    return permissions(job).get("id-token") == "write"


def secrets(job: dict) -> set[str]:
    return {
        name
        for text in strings(job)
        for name in SECRET_REFERENCE.findall(text)
        if name != "GITHUB_TOKEN"
    }


def uses(step: dict, action: str) -> bool:
    return str(step.get("uses", "")).split("@", 1)[0] == action


def excludes_spellotron(job: dict) -> bool:
    condition = str(job.get("if", ""))
    return "!startsWith(" in condition and SPELLOTRON_TAG in condition


def load(root: Path, relative: str, failures: list[str]) -> dict:
    path = root / relative
    if not path.is_file():
        failures.append(f"{relative} is missing")
        return {}
    loaded = yaml.safe_load(path.read_text(encoding="utf-8"))
    return loaded if isinstance(loaded, dict) else {}


def check_common(label: str, workflow: dict, failures: list[str]) -> None:
    top = workflow.get("permissions", {})
    if not isinstance(top, dict) or top != {"contents": "read"}:
        failures.append(f"{label}: workflow permissions must default to contents: read alone")

    for name, job in (workflow.get("jobs") or {}).items():
        if not isinstance(job, dict):
            continue
        privileged = writes(job) or oidc(job) or bool(secrets(job))

        if privileged and job.get("environment") != ENVIRONMENT:
            reusable_call = "uses" in job
            if not reusable_call and not excludes_spellotron(job):
                failures.append(
                    f"{label}: job '{name}' holds write permissions, OIDC, or secrets without "
                    f"the '{ENVIRONMENT}' environment"
                )

        if job.get("secrets") == "inherit":
            failures.append(f"{label}: job '{name}' passes every secret with 'secrets: inherit'")

        if privileged or job.get("environment") == ENVIRONMENT:
            for step in steps(job):
                if uses(step, "actions/checkout"):
                    persisted = (step.get("with") or {}).get("persist-credentials", True)
                    if persisted not in (False, "false"):
                        failures.append(
                            f"{label}: job '{name}' checks out with persisted credentials"
                        )

        if privileged or job.get("environment") == ENVIRONMENT:
            for command in runs(job):
                for line in command.splitlines():
                    if re.search(r"\bnpm\s+ci\b", line) and "--ignore-scripts" not in line:
                        failures.append(
                            f"{label}: job '{name}' runs 'npm ci' with lifecycle scripts enabled"
                        )

        for text in strings(job):
            if "--clobber" in text:
                failures.append(f"{label}: job '{name}' replaces release assets with --clobber")
            if SECRET_ARGUMENT.search(text):
                failures.append(f"{label}: job '{name}' passes a credential as a process argument")
            if REGISTRY_TOKEN.search(text):
                failures.append(
                    f"{label}: job '{name}' uses a long-lived npm token instead of trusted publishing"
                )


def check_release(root: Path, workflow: dict, failures: list[str]) -> None:
    label = RELEASE_WORKFLOW
    jobs = workflow.get("jobs") or {}

    triggers = workflow.get("on", workflow.get(True, {})) or {}
    if "workflow_call" not in triggers:
        failures.append(f"{label}: must be called by the host release workflow")

    for name in RELEASE_JOBS:
        if name not in jobs:
            failures.append(f"{label}: expected job '{name}' does not exist")
    for name in GATED_RELEASE_JOBS:
        if name in jobs and jobs[name].get("environment") != ENVIRONMENT:
            failures.append(f"{label}: job '{name}' is not gated by the '{ENVIRONMENT}' environment")

    build = jobs.get(BUILD_JOB, {})
    if build.get("if") != TAG_GUARD:
        failures.append(f"{label}: '{BUILD_JOB}' must reject other crates' tags")

    # Compilation runs dependency build scripts and procedural macros, which must never share a
    # job with the authority to change the release or mint provenance.
    for name, job in jobs.items():
        if not (writes(job) or oidc(job) or secrets(job)):
            continue
        for command in runs(job):
            if COMPILE_COMMAND.search(command):
                failures.append(f"{label}: job '{name}' compiles code while holding credentials")
        for step in steps(job):
            if uses(step, "taiki-e/upload-rust-binary-action"):
                failures.append(f"{label}: job '{name}' compiles release binaries while holding credentials")

    for step in steps(build):
        if uses(step, "taiki-e/upload-rust-binary-action"):
            settings = step.get("with") or {}
            if settings.get("dry-run") not in (True, "true"):
                failures.append(f"{label}: '{BUILD_JOB}' lets the build action upload to the release")
            if settings.get("profile") != "dist":
                failures.append(f"{label}: '{BUILD_JOB}' does not build with the dist profile")

    for name, script in LAUNCHER_JOBS.items():
        if name not in jobs:
            continue
        commands = runs(jobs[name])
        if not any("verify-release.sh" in command for command in commands):
            failures.append(f"{label}: '{name}' does not verify the release attestations")
        if not any("release_checksums.py" in command for command in commands):
            failures.append(f"{label}: '{name}' does not record the release archive checksums")
        if not any(
            script in line and "--checksums" in line
            for command in commands
            for line in command.splitlines()
        ):
            failures.append(f"{label}: '{name}' does not embed the release checksums in its package")

    check_targets(root, label, jobs, failures)
    check_publication_order(label, jobs, failures)


def check_targets(root: Path, label: str, jobs: dict, failures: list[str]) -> None:
    build = jobs.get(BUILD_JOB, {})
    include = (((build.get("strategy") or {}).get("matrix") or {}).get("include")) or []
    built = [entry.get("target") for entry in include if isinstance(entry, dict)]
    attest_matrix = ((jobs.get(ATTEST_JOB, {}).get("strategy") or {}).get("matrix") or {})
    if sorted(attest_matrix.get("target") or []) != sorted(built):
        failures.append(f"{label}: '{ATTEST_JOB}' does not attest exactly the built targets")
    publish_script = "\n".join(runs(jobs.get(PUBLISH_JOB, {})))
    for target in built:
        if target not in publish_script:
            failures.append(f"{label}: '{PUBLISH_JOB}' does not require the {target} assets")

    # A distributed binary must start on every CPU of its architecture, so any raised
    # `target-cpu` in the repository configuration is replaced for the release build.
    if (build.get("env") or {}).get("RUSTFLAGS") != "${{ matrix.rustflags }}":
        failures.append(f"{label}: '{BUILD_JOB}' does not take RUSTFLAGS from its matrix")
    config = root / CARGO_CONFIG
    raised: set[str] = set()
    if config.is_file():
        current = None
        for line in config.read_text(encoding="utf-8").splitlines():
            header = re.match(r"\s*\[target\.([^\]]+)\]", line)
            if header:
                current = header.group(1).strip("'\"")
            elif current and "target-cpu" in line:
                raised.add(current)
    for entry in include:
        if not isinstance(entry, dict) or entry.get("target") not in raised:
            continue
        flags = str(entry.get("rustflags", ""))
        baseline = f"target-cpu={str(entry['target']).split('-', 1)[0].replace('_', '-')}"
        if not re.search(re.escape(baseline) + r"(?![\w-])", flags):
            failures.append(
                f"{label}: {entry['target']} inherits a raised target-cpu; set '{baseline}'"
            )

    manifest = root / CARGO_MANIFEST
    if not manifest.is_file() or "[profile.dist]" not in manifest.read_text(encoding="utf-8"):
        failures.append(f"{CARGO_MANIFEST}: the dist profile used by release builds is missing")


def check_publication_order(label: str, jobs: dict, failures: list[str]) -> None:
    uploaders = [
        name for name, job in jobs.items() if any("gh release upload" in run for run in runs(job))
    ]
    publishers = [
        name for name, job in jobs.items() if any("--draft=false" in run for run in runs(job))
    ]
    if publishers != [PUBLISH_JOB]:
        failures.append(f"{label}: only '{PUBLISH_JOB}' may publish the draft release")
        return

    before_publication = ancestors(jobs, PUBLISH_JOB)
    for name in uploaders:
        if name not in before_publication:
            failures.append(f"{label}: job '{name}' uploads assets that publication does not wait for")
    if VERIFY_JOB not in before_publication:
        failures.append(f"{label}: publication does not wait for '{VERIFY_JOB}'")
    for name in CHANNEL_JOBS:
        if name in jobs and not {PUBLISH_JOB, VERIFY_JOB} <= ancestors(jobs, name):
            failures.append(f"{label}: job '{name}' publishes before the release is verified and published")


def check_host(workflow: dict, failures: list[str]) -> None:
    label = HOST_WORKFLOW
    jobs = workflow.get("jobs") or {}
    for name in HOST_JOBS:
        if name not in jobs:
            failures.append(f"{label}: expected job '{name}' does not exist")

    draft = jobs.get(HOST_DRAFT_JOB, {})
    if SPELLOTRON_TAG not in str(draft.get("if", "")) or excludes_spellotron(draft):
        failures.append(f"{label}: '{HOST_DRAFT_JOB}' must run for Spellotron tags")
    if draft.get("environment") != ENVIRONMENT:
        failures.append(f"{label}: '{HOST_DRAFT_JOB}' is not gated by the '{ENVIRONMENT}' environment")
    for name, job in jobs.items():
        creators = [run for run in runs(job) if ARK_RELEASE.search(run)]
        if name == HOST_DRAFT_JOB and not creators:
            failures.append(f"{label}: '{HOST_DRAFT_JOB}' does not invoke the Ark publisher")
        if not excludes_spellotron(job) and any("--draft" not in run.split() for run in creators):
            failures.append(f"{label}: job '{name}' creates a published Spellotron release instead of a draft")

    call = jobs.get(HOST_CALL_JOB, {})
    if HOST_DRAFT_JOB not in needs(call):
        failures.append(f"{label}: '{HOST_CALL_JOB}' does not wait for the draft release")


def check_document(root: Path, workflows: list[dict], failures: list[str]) -> None:
    path = root / GOVERNANCE_DOC
    text = path.read_text(encoding="utf-8") if path.is_file() else ""
    for workflow in workflows:
        for name, job in (workflow.get("jobs") or {}).items():
            if isinstance(job, dict) and job.get("environment") == ENVIRONMENT and f"`{name}`" not in text:
                failures.append(f"{GOVERNANCE_DOC}: gated job '{name}' is not listed")


def main(argv: list[str]) -> int:
    root = Path(argv[1]).resolve() if len(argv) > 1 else Path(__file__).resolve().parents[2]
    failures: list[str] = []

    release = load(root, RELEASE_WORKFLOW, failures)
    host = load(root, HOST_WORKFLOW, failures)
    check_common(RELEASE_WORKFLOW, release, failures)
    check_common(HOST_WORKFLOW, host, failures)
    check_release(root, release, failures)
    check_host(host, failures)
    check_document(root, [release, host], failures)

    if failures:
        for failure in failures:
            print(f"FAIL: {failure}", file=sys.stderr)
        return 1

    print("release-governance: all workflow controls verified")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
