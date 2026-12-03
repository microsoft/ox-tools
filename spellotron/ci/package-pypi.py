#!/usr/bin/env python3

"""Build and validate the publishable PyPI artifacts for `spellotron`.

The `spellotron` PyPI package is a pure-Python launcher: it has no compiled
parts and no runtime dependencies, so a correct wheel and sdist can be produced
from the standard library alone, deterministically and without contacting any
registry. This script does exactly that and then checks that what it built names
the project `spellotron`, carries the version and entry point the launcher
needs, and maps every host to one of the eight published release targets.

    python3 spellotron/ci/package-pypi.py            # build into pypi/dist and validate
    python3 spellotron/ci/package-pypi.py --outdir X # build elsewhere
    python3 spellotron/ci/package-pypi.py --checksums FILE  # embed release digests

`--checksums` takes the output of `release_checksums.py` and embeds it as the
`spellotron._checksums` module. The launcher refuses to install a release it
carries no digests for, so the publish job always passes it.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import io
import json
import sys
import tarfile
import tomllib
import zipfile
from email.message import Message
from pathlib import Path

import release_checksums

ROOT = Path(__file__).resolve().parents[2]
PYPI = ROOT / "spellotron" / "packaging" / "pypi"
SRC = PYPI / "src"
PACKAGE = "spellotron"
CHECKSUMS_MODULE = f"{PACKAGE}/_checksums.py"


def load_project() -> dict:
    with (PYPI / "pyproject.toml").open("rb") as handle:
        data = tomllib.load(handle)
    return data["project"]


def package_files() -> list[Path]:
    return sorted(
        path
        for path in (SRC / PACKAGE).rglob("*.py")
        if "__pycache__" not in path.parts
    )


def package_sources(checksums: dict | None) -> dict[str, bytes]:
    """The package modules keyed by their path below `src`, plus any embedded checksums."""
    sources = {path.relative_to(SRC).as_posix(): path.read_bytes() for path in package_files()}
    if checksums is not None:
        sources[CHECKSUMS_MODULE] = (
            '"""SHA-256 digests of the release archives, embedded when the package was published."""\n'
            "\n"
            f"CHECKSUMS = {json.dumps(checksums, indent=4)}\n"
        ).encode("utf-8")
    return sources


def core_metadata(project: dict) -> str:
    message = Message()
    message["Metadata-Version"] = "2.4"
    message["Name"] = project["name"]
    message["Version"] = project["version"]
    message["Summary"] = project["description"]
    message["Requires-Python"] = project["requires-python"]
    if isinstance(project.get("license"), str):
        message["License-Expression"] = project["license"]
    for pattern in project.get("license-files", []):
        message["License-File"] = pattern
    for author in project.get("authors", []):
        if "name" in author:
            message["Author"] = author["name"]
    for classifier in project.get("classifiers", []):
        message["Classifier"] = classifier
    if project.get("keywords"):
        message["Keywords"] = ",".join(project["keywords"])
    for label, url in project.get("urls", {}).items():
        message["Project-URL"] = f"{label}, {url}"
    readme = project.get("readme")
    if readme:
        message["Description-Content-Type"] = "text/markdown"
    body = (PYPI / readme).read_text(encoding="utf-8") if readme else ""
    message.set_payload(body)
    return message.as_string()


def _record_line(name: str, data: bytes) -> str:
    digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=").decode()
    return f"{name},sha256={digest},{len(data)}"


def build_wheel(project: dict, outdir: Path, sources: dict[str, bytes]) -> Path:
    name = project["name"]
    version = project["version"]
    dist_info = f"{name}-{version}.dist-info"
    wheel_path = outdir / f"{name}-{version}-py3-none-any.whl"

    entries: dict[str, bytes] = dict(sources)

    for pattern in project.get("license-files", []):
        for license_path in PYPI.glob(pattern):
            entries[f"{dist_info}/licenses/{license_path.name}"] = license_path.read_bytes()

    entries[f"{dist_info}/METADATA"] = core_metadata(project).encode("utf-8")
    entries[f"{dist_info}/WHEEL"] = (
        "Wheel-Version: 1.0\n"
        "Generator: package-pypi (spellotron)\n"
        "Root-Is-Purelib: true\n"
        "Tag: py3-none-any\n"
    ).encode("utf-8")
    scripts = project.get("scripts", {})
    entry_points = "[console_scripts]\n" + "".join(
        f"{command} = {reference}\n" for command, reference in scripts.items()
    )
    entries[f"{dist_info}/entry_points.txt"] = entry_points.encode("utf-8")

    record_name = f"{dist_info}/RECORD"
    record = "".join(f"{_record_line(name, data)}\n" for name, data in entries.items())
    record += f"{record_name},,\n"
    entries[record_name] = record.encode("utf-8")

    outdir.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(wheel_path, "w", zipfile.ZIP_DEFLATED) as wheel:
        for member, data in entries.items():
            info = zipfile.ZipInfo(member, date_time=(1980, 1, 1, 0, 0, 0))
            info.external_attr = 0o644 << 16
            wheel.writestr(info, data)
    return wheel_path


def build_sdist(project: dict, outdir: Path, sources: dict[str, bytes]) -> Path:
    name = project["name"]
    version = project["version"]
    root = f"{name}-{version}"
    sdist_path = outdir / f"{name}-{version}.tar.gz"

    members: dict[str, bytes] = {}
    members[f"{root}/pyproject.toml"] = (PYPI / "pyproject.toml").read_bytes()
    readme = project.get("readme")
    if readme:
        members[f"{root}/{readme}"] = (PYPI / readme).read_bytes()
    for pattern in project.get("license-files", []):
        for license_path in PYPI.glob(pattern):
            members[f"{root}/{license_path.name}"] = license_path.read_bytes()
    for member, data in sources.items():
        members[f"{root}/src/{member}"] = data
    members[f"{root}/PKG-INFO"] = core_metadata(project).encode("utf-8")

    outdir.mkdir(parents=True, exist_ok=True)
    with tarfile.open(sdist_path, "w:gz") as sdist:
        for member, data in sorted(members.items()):
            info = tarfile.TarInfo(member)
            info.size = len(data)
            info.mtime = 315532800  # 1980-01-01, for reproducibility
            sdist.addfile(info, io.BytesIO(data))
    return sdist_path


def validate(project: dict, wheel_path: Path, sdist_path: Path, embedded: bool) -> None:
    problems: list[str] = []

    if project["name"] != PACKAGE:
        problems.append(f"project name is {project['name']!r}, not {PACKAGE!r}")

    scripts = project.get("scripts", {})
    if scripts.get(PACKAGE) != "spellotron._cli:main":
        problems.append("the `spellotron` console script is not wired to spellotron._cli:main")

    if project.get("dependencies"):
        problems.append(f"the launcher should have no runtime dependencies: {project['dependencies']!r}")

    # The launcher must know all eight release targets and map every host to one.
    sys.path.insert(0, str(SRC))
    from spellotron import _release  # noqa: E402

    if len(_release.RELEASE_TARGETS) != 8:
        problems.append(f"expected 8 release targets, found {len(_release.RELEASE_TARGETS)}")
    for (system, machine), target in _release.HOST_TARGETS.items():
        if target not in _release.RELEASE_TARGETS:
            problems.append(f"host {system}/{machine} maps to unknown target {target}")

    if wheel_path.name != f"{PACKAGE}-{project['version']}-py3-none-any.whl":
        problems.append(f"wheel is not the expected pure-Python artifact: {wheel_path.name}")

    with zipfile.ZipFile(wheel_path) as wheel:
        names = wheel.namelist()
        dist_info = f"{PACKAGE}-{project['version']}.dist-info"
        for required in ("METADATA", "WHEEL", "RECORD", "entry_points.txt"):
            if f"{dist_info}/{required}" not in names:
                problems.append(f"wheel is missing {dist_info}/{required}")
        if f"{PACKAGE}/_cli.py" not in names:
            problems.append("wheel does not contain the launcher module")
        if embedded and CHECKSUMS_MODULE not in names:
            problems.append("wheel does not contain the release checksums")
        metadata = wheel.read(f"{dist_info}/METADATA").decode("utf-8")
        if f"Name: {PACKAGE}" not in metadata:
            problems.append("wheel METADATA does not name the project spellotron")

    with tarfile.open(sdist_path, "r:*") as sdist:
        sdist_names = sdist.getnames()
    root = f"{PACKAGE}-{project['version']}"
    required_members = ["pyproject.toml", "PKG-INFO", f"src/{PACKAGE}/_cli.py"]
    if embedded:
        required_members.append(f"src/{CHECKSUMS_MODULE}")
    for required in required_members:
        if f"{root}/{required}" not in sdist_names:
            problems.append(f"sdist is missing {required}")

    if problems:
        raise SystemExit("PyPI packaging validation failed:\n  " + "\n  ".join(problems))


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--outdir", default=str(PYPI / "dist"))
    parser.add_argument("--checksums", type=Path)
    arguments = parser.parse_args()

    project = load_project()
    checksums = None
    if arguments.checksums is not None:
        checksums = release_checksums.load(arguments.checksums, project["version"])
    sources = package_sources(checksums)
    outdir = Path(arguments.outdir)
    wheel_path = build_wheel(project, outdir, sources)
    sdist_path = build_sdist(project, outdir, sources)
    validate(project, wheel_path, sdist_path, checksums is not None)
    print(f"built and validated {wheel_path.name} and {sdist_path.name} in {outdir}")


if __name__ == "__main__":
    main()
