#!/usr/bin/env python3
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Record the SHA-256 of every release archive for the npm and PyPI launchers.

The launchers verify a downloaded archive against digests embedded in the
package itself, so replacing an archive and its sidecar on the release page is
not enough to make them run a different binary. The publish jobs run this over
the archives whose attestations they have just verified, then hand the result
to `package-npm.py` and `package-pypi.py` through `--checksums`.

    python3 spellotron/ci/release_checksums.py --assets DIR --version 0.1.0 --out FILE

The output is `{"version": ..., "archives": {target: sha256}}` and must name
every release target. Each archive's build-time `.sha256` sidecar must agree
with the digest computed here, which catches a mixed-up asset directory.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
from pathlib import Path

SRC = Path(__file__).resolve().parents[1] / "packaging" / "pypi" / "src"
DIGEST = re.compile(r"[0-9a-f]{64}")


def release_targets() -> dict[str, str]:
    sys.path.insert(0, str(SRC))
    from spellotron import _release  # noqa: E402

    return dict(_release.RELEASE_TARGETS)


def compute(assets: Path, version: str) -> dict:
    archives: dict[str, str] = {}
    problems: list[str] = []
    for target, extension in release_targets().items():
        archive = assets / f"spellotron-{target}.{extension}"
        if not archive.is_file():
            problems.append(f"{archive.name} is missing")
            continue
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        sidecar = archive.with_name(f"{archive.name}.sha256")
        recorded = sidecar.read_text(encoding="utf-8").split()[:1] if sidecar.is_file() else []
        if [field.lower() for field in recorded] != [digest]:
            problems.append(f"{sidecar.name} does not record the digest of {archive.name}")
        archives[target] = digest
    if problems:
        raise SystemExit("release checksums failed:\n  " + "\n  ".join(problems))
    return {"version": version, "archives": archives}


def load(path: Path, version: str) -> dict:
    """Read a checksum file and refuse one that does not cover exactly this release."""
    data = json.loads(path.read_text(encoding="utf-8"))
    problems: list[str] = []
    if not isinstance(data, dict):
        raise SystemExit(f"{path}: release checksums must be a JSON object")
    if data.get("version") != version:
        problems.append(f"checksums are for release {data.get('version')!r}, not {version!r}")
    archives = data.get("archives")
    if not isinstance(archives, dict) or set(archives) != set(release_targets()):
        problems.append("checksums must name exactly the release targets")
    elif not all(isinstance(digest, str) and DIGEST.fullmatch(digest) for digest in archives.values()):
        problems.append("every checksum must be a lowercase SHA-256 digest")
    if problems:
        raise SystemExit(f"{path}: invalid release checksums:\n  " + "\n  ".join(problems))
    return {"version": version, "archives": dict(sorted(archives.items()))}


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--assets", required=True, type=Path)
    parser.add_argument("--version", required=True)
    parser.add_argument("--out", required=True, type=Path)
    arguments = parser.parse_args()

    checksums = compute(arguments.assets, arguments.version)
    arguments.out.write_text(json.dumps(checksums, indent=2) + "\n", encoding="utf-8")
    print(f"recorded {len(checksums['archives'])} archive checksums for {arguments.version}")


if __name__ == "__main__":
    main()
