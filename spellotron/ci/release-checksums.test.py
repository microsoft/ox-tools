#!/usr/bin/env python3
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Test the archive digests the publish jobs embed in the npm and PyPI launchers.

    python3 spellotron/ci/release-checksums.test.py
"""

from __future__ import annotations

import ast
import hashlib
import importlib.util
import json
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import release_checksums  # noqa: E402


def load_script(name: str):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), HERE / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class ReleaseChecksums(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.assets = Path(work.name)
        self.archives = {}
        for target, extension in release_checksums.release_targets().items():
            archive = self.assets / f"spellotron-{target}.{extension}"
            archive.write_bytes(target.encode())
            digest = hashlib.sha256(target.encode()).hexdigest()
            (self.assets / f"{archive.name}.sha256").write_text(f"{digest}  {archive.name}\n", encoding="utf-8")
            self.archives[target] = digest

    def test_records_every_archive_digest_and_loads_them_back(self):
        recorded = release_checksums.compute(self.assets, "1.2.3")
        self.assertEqual(recorded, {"version": "1.2.3", "archives": self.archives})
        path = self.assets / "checksums.json"
        path.write_text(json.dumps(recorded), encoding="utf-8")
        self.assertEqual(release_checksums.load(path, "1.2.3"), recorded)

    def test_refuses_a_missing_archive_or_a_sidecar_that_disagrees(self):
        target, extension = next(iter(release_checksums.release_targets().items()))
        (self.assets / f"spellotron-{target}.{extension}.sha256").write_text("0" * 64, encoding="utf-8")
        missing = next(self.assets.glob("spellotron-*.zip"))
        missing.unlink()
        with self.assertRaises(SystemExit) as failure:
            release_checksums.compute(self.assets, "1.2.3")
        self.assertIn(f"does not record the digest of spellotron-{target}", str(failure.exception))
        self.assertIn(f"{missing.name} is missing", str(failure.exception))

    def test_load_refuses_another_release_or_an_incomplete_target_set(self):
        path = self.assets / "checksums.json"
        path.write_text(json.dumps({"version": "1.2.3", "archives": self.archives}), encoding="utf-8")
        with self.assertRaisesRegex(SystemExit, "not '1.2.4'"):
            release_checksums.load(path, "1.2.4")
        partial = dict(list(self.archives.items())[1:])
        path.write_text(json.dumps({"version": "1.2.3", "archives": partial}), encoding="utf-8")
        with self.assertRaisesRegex(SystemExit, "exactly the release targets"):
            release_checksums.load(path, "1.2.3")

    def test_the_pypi_package_embeds_a_module_with_exactly_these_digests(self):
        checksums = {"version": "1.2.3", "archives": self.archives}
        sources = load_script("package-pypi").package_sources(checksums)
        tree = ast.parse(sources["spellotron/_checksums.py"])
        assignments = {
            node.targets[0].id: ast.literal_eval(node.value)
            for node in tree.body
            if isinstance(node, ast.Assign)
            and len(node.targets) == 1
            and isinstance(node.targets[0], ast.Name)
        }
        self.assertEqual(assignments["CHECKSUMS"], checksums)
        self.assertNotIn("spellotron/_checksums.py", load_script("package-pypi").package_sources(None))


if __name__ == "__main__":
    unittest.main()
