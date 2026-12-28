#!/usr/bin/env bash
set -euo pipefail

root=$(git rev-parse --show-toplevel)
cd "$root"

work=$(mktemp -d "${TMPDIR:-/tmp}/spellotron-pypi.XXXXXXXX")
trap 'rm -rf "$work"' EXIT

# The builder validates as it goes; a non-zero exit fails the test on its own.
python3 spellotron/ci/package-pypi.py --outdir "$work/dist"

wheel="$work/dist/spellotron-0.1.0-py3-none-any.whl"
sdist="$work/dist/spellotron-0.1.0.tar.gz"
test -f "$wheel" || { echo "wheel was not built" >&2; exit 1; }
test -f "$sdist" || { echo "sdist was not built" >&2; exit 1; }

# The wheel must be internally consistent (RECORD digests) and importable.
python3 - "$wheel" <<'PY'
import base64
import hashlib
import sys
import tempfile
import zipfile

wheel = sys.argv[1]
with zipfile.ZipFile(wheel) as archive:
    record = archive.read("spellotron-0.1.0.dist-info/RECORD").decode().splitlines()
    for line in record:
        name, algorithm, size = line.rsplit(",", 2)
        if not algorithm:
            continue
        data = archive.read(name)
        digest = "sha256=" + base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=").decode()
        if digest != algorithm or str(len(data)) != size:
            raise SystemExit(f"RECORD entry does not match for {name}")
    with tempfile.TemporaryDirectory() as unpacked:
        archive.extractall(unpacked)
        sys.path.insert(0, unpacked)
        from spellotron import _cli, _release
        assert callable(_cli.main)
        assert len(_release.RELEASE_TARGETS) == 8
print("wheel RECORD verified and package imports")
PY

# The launcher's own offline unit tests.
python3 -m unittest discover -s spellotron/packaging/pypi/tests -v
