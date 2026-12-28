"""Offline tests for the PyPI launcher.

Nothing here touches the network: the download path is exercised with a fake
opener, and extraction runs against archives built in the test's own temporary
directory.
"""

import hashlib
import io
import os
import sys
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))

from spellotron import _release  # noqa: E402
from spellotron import _cli  # noqa: E402


def build_tar(path: Path, names: dict[str, bytes]) -> None:
    with tarfile.open(path, "w:gz") as archive:
        for name, data in names.items():
            info = tarfile.TarInfo(name)
            info.size = len(data)
            archive.addfile(info, io.BytesIO(data))


def build_zip(path: Path, names: dict[str, bytes]) -> None:
    with zipfile.ZipFile(path, "w") as archive:
        for name, data in names.items():
            archive.writestr(name, data)


class TargetResolution(unittest.TestCase):
    def test_every_host_maps_to_a_published_target(self):
        for (system, machine), target in _release.HOST_TARGETS.items():
            resolved, extension = _release.resolve_target(system, machine)
            self.assertEqual(resolved, target)
            self.assertEqual(extension, _release.RELEASE_TARGETS[target])

    def test_all_eight_release_targets_are_known(self):
        self.assertEqual(len(_release.RELEASE_TARGETS), 8)
        for target, extension in _release.RELEASE_TARGETS.items():
            self.assertIn(extension, ("tar.gz", "zip"))
            self.assertEqual(
                extension,
                "zip" if target.endswith("windows-msvc") else "tar.gz",
            )

    def test_machine_aliases_normalize(self):
        self.assertEqual(_release.normalize_machine("AMD64"), "x86_64")
        self.assertEqual(_release.normalize_machine("arm64"), "aarch64")
        self.assertEqual(_release.normalize_machine("ARM64"), "aarch64")

    def test_unknown_platform_is_named(self):
        with self.assertRaises(_release.ReleaseError):
            _release.resolve_target("Plan9", "pdp11")

    def test_windows_executable_and_urls(self):
        self.assertEqual(_release.executable_name("x86_64-pc-windows-msvc"), "spellotron.exe")
        self.assertEqual(_release.executable_name("x86_64-apple-darwin"), "spellotron")
        archive = _release.release_url("1.2.3", "x86_64-apple-darwin", "tar.gz")
        self.assertTrue(archive.endswith("/cargo-spellotron-v1.2.3/spellotron-x86_64-apple-darwin.tar.gz"))


class Checksums(unittest.TestCase):
    def test_expected_digest_comes_only_from_checksums_for_this_release_and_target(self):
        digest = "a" * 64
        checksums = {"version": "1.0.0", "archives": {"x86_64-apple-darwin": digest}}
        self.assertEqual(_release.expected_digest(checksums, "1.0.0", "x86_64-apple-darwin"), digest)
        with self.assertRaisesRegex(_release.ReleaseError, "no release checksums"):
            _release.expected_digest(None, "1.0.0", "x86_64-apple-darwin")
        with self.assertRaisesRegex(_release.ReleaseError, "for release 1.0.0, not 1.0.1"):
            _release.expected_digest(checksums, "1.0.1", "x86_64-apple-darwin")
        with self.assertRaisesRegex(_release.ReleaseError, "no checksum for aarch64-apple-darwin"):
            _release.expected_digest(checksums, "1.0.0", "aarch64-apple-darwin")
        malformed = {"version": "1.0.0", "archives": {"x86_64-apple-darwin": "Z" * 64}}
        with self.assertRaisesRegex(_release.ReleaseError, "no checksum"):
            _release.expected_digest(malformed, "1.0.0", "x86_64-apple-darwin")

    def test_verify_accepts_matching_and_rejects_tampering(self):
        data = b"a release archive"
        digest = hashlib.sha256(data).hexdigest()
        _release.verify_checksum(data, digest)
        with self.assertRaises(_release.ReleaseError):
            _release.verify_checksum(b"tampered", digest)


class Extraction(unittest.TestCase):
    def test_extracts_only_the_binary_from_tar(self):
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            archive = work / "spellotron-x86_64-unknown-linux-musl.tar.gz"
            build_tar(archive, {"spellotron": b"binary", "README.md": b"docs", "LICENSE": b"mit"})
            out = _release.extract_binary(archive, "x86_64-unknown-linux-musl", work / "dest")
            self.assertEqual(out.read_bytes(), b"binary")
            self.assertTrue(os.access(out, os.X_OK))

    def test_extracts_binary_from_zip(self):
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            archive = work / "spellotron-x86_64-pc-windows-msvc.zip"
            build_zip(archive, {"spellotron.exe": b"winbin", "README.md": b"docs"})
            out = _release.extract_binary(archive, "x86_64-pc-windows-msvc", work / "dest")
            self.assertEqual(out.read_bytes(), b"winbin")

    def test_rejects_traversal_member(self):
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            archive = work / "evil.tar.gz"
            with tarfile.open(archive, "w:gz") as tar:
                info = tarfile.TarInfo("../escape")
                info.size = 1
                tar.addfile(info, io.BytesIO(b"x"))
            with self.assertRaises(_release.ReleaseError):
                _release.extract_binary(archive, "x86_64-unknown-linux-musl", work / "dest")

    def test_rejects_symlink_member(self):
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            archive = work / "link.tar.gz"
            with tarfile.open(archive, "w:gz") as tar:
                info = tarfile.TarInfo("spellotron")
                info.type = tarfile.SYMTYPE
                info.linkname = "/etc/passwd"
                tar.addfile(info)
            with self.assertRaises(_release.ReleaseError):
                _release.extract_binary(archive, "x86_64-unknown-linux-musl", work / "dest")

    def test_missing_binary_is_reported(self):
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            archive = work / "empty.tar.gz"
            build_tar(archive, {"README.md": b"docs"})
            with self.assertRaises(_release.ReleaseError):
                _release.extract_binary(archive, "x86_64-unknown-linux-musl", work / "dest")


class Cache(unittest.TestCase):
    def test_cache_override_is_honored(self):
        environ = {"SPELLOTRON_CACHE_DIR": "/custom/cache"}
        root = _release.cache_root(environ)
        self.assertEqual(root, Path("/custom/cache"))
        binary = _release.cached_binary("1.0.0", "x86_64-apple-darwin", environ)
        self.assertEqual(binary, Path("/custom/cache/1.0.0/x86_64-apple-darwin/spellotron"))

    def test_install_is_atomic_and_executable(self):
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            source = work / "src.tar.gz"
            build_tar(source, {"spellotron": b"payload"})
            archive_bytes = source.read_bytes()
            environ = {"SPELLOTRON_CACHE_DIR": str(work / "cache")}
            installed = _release.install_atomically(
                archive_bytes, "2.0.0", "x86_64-unknown-linux-musl", "tar.gz", environ
            )
            self.assertEqual(installed.read_bytes(), b"payload")
            self.assertTrue(os.access(installed, os.X_OK))
            self.assertEqual(
                installed, _release.cached_binary("2.0.0", "x86_64-unknown-linux-musl", environ)
            )
            # No staging directories are left behind.
            leftovers = [p for p in installed.parent.iterdir() if p.name.startswith(".spellotron-")]
            self.assertEqual(leftovers, [])


class Download(unittest.TestCase):
    def test_bounded_download_rejects_oversized_content_length(self):
        class Response(io.BytesIO):
            headers = {"Content-Length": str(_release.MAX_ARCHIVE_BYTES + 1)}

            def __enter__(self):
                return self

            def __exit__(self, *exc):
                return False

        def opener(request, timeout):
            return Response(b"")

        with self.assertRaises(_release.ReleaseError):
            _release.download("https://example/archive", opener=opener)

    def test_retries_then_succeeds(self):
        attempts = {"count": 0}
        payload = b"the archive bytes"

        class Response(io.BytesIO):
            headers = {"Content-Length": str(len(payload))}

            def __enter__(self):
                return self

            def __exit__(self, *exc):
                return False

        def opener(request, timeout):
            attempts["count"] += 1
            if attempts["count"] < 2:
                raise TimeoutError("slow")
            return Response(payload)

        _release.time.sleep = lambda _seconds: None  # keep the test fast
        data = _release.download("https://example/archive", opener=opener)
        self.assertEqual(data, payload)
        self.assertEqual(attempts["count"], 2)


class EndToEndLaunch(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.work = Path(work.name)
        self.target, self.extension = _release.resolve_target()
        self.environ = {"SPELLOTRON_CACHE_DIR": str(self.work / "cache")}
        self.fetched: list[str] = []
        original = _release.download
        self.addCleanup(setattr, _release, "download", original)

    def host_archive(self, contents: bytes) -> bytes:
        source = self.work / f"archive-{len(list(self.work.iterdir()))}"
        payload = {_release.executable_name(self.target): contents}
        if self.extension == "zip":
            build_zip(source, payload)
        else:
            build_tar(source, payload)
        return source.read_bytes()

    def serve(self, archive: bytes) -> None:
        """Serve ``archive`` with a sidecar matching it, as if both were replaced on the release page."""

        def fake_download(url, *, opener=None):
            self.fetched.append(url)
            if url.endswith(".sha256"):
                return f"{hashlib.sha256(archive).hexdigest()}  archive\n".encode()
            return archive

        _release.download = fake_download

    def checksums_for(self, archive: bytes) -> dict:
        return {"version": "3.1.4", "archives": {self.target: hashlib.sha256(archive).hexdigest()}}

    def test_ensure_binary_installs_a_matching_archive_once_then_caches(self):
        archive = self.host_archive(b"#!/bin/true\n")
        self.serve(archive)
        checksums = self.checksums_for(archive)
        first = _cli.ensure_binary("3.1.4", self.environ, checksums)
        self.assertTrue(Path(first).exists())
        self.assertEqual(len(self.fetched), 1)
        self.assertFalse(self.fetched[0].endswith(".sha256"))
        second = _cli.ensure_binary("3.1.4", self.environ, checksums)
        self.assertEqual(first, second)
        self.assertEqual(len(self.fetched), 1)

    def test_ensure_binary_refuses_an_archive_replaced_together_with_its_sidecar(self):
        genuine = self.host_archive(b"#!/bin/true\n")
        self.serve(self.host_archive(b"#!/bin/false\n"))
        with self.assertRaisesRegex(_release.ReleaseError, "failed checksum verification"):
            _cli.ensure_binary("3.1.4", self.environ, self.checksums_for(genuine))
        self.assertFalse(_release.cached_binary("3.1.4", self.target, self.environ).exists())

    def test_ensure_binary_refuses_a_target_missing_from_the_embedded_checksums(self):
        archive = self.host_archive(b"#!/bin/true\n")
        self.serve(archive)
        checksums = {"version": "3.1.4", "archives": {"sparc-sun-solaris": hashlib.sha256(archive).hexdigest()}}
        with self.assertRaisesRegex(_release.ReleaseError, "no checksum for"):
            _cli.ensure_binary("3.1.4", self.environ, checksums)
        self.assertEqual(self.fetched, [])


class SignalPropagation(unittest.TestCase):
    def exit_code_for(self, returncode):
        import types

        def resolved(_version):
            return "spellotron"

        def terminated(_command, check):
            return types.SimpleNamespace(returncode=returncode)

        return _cli.main([], ensure=resolved, run=terminated)

    def test_sigint_returns_130(self):
        import signal
        self.assertEqual(self.exit_code_for(-signal.SIGINT), 130)

    def test_sigterm_returns_143(self):
        import signal
        self.assertEqual(self.exit_code_for(-signal.SIGTERM), 143)

    def test_sigkill_returns_137(self):
        self.assertEqual(self.exit_code_for(-9), 137)

    def test_positive_exit_code_preserved(self):
        self.assertEqual(self.exit_code_for(42), 42)


class LauncherExitCodes(unittest.TestCase):
    def test_launcher_failures_exit_2_while_the_checker_status_passes_through(self):
        import contextlib
        import types

        def failing(_version):
            raise _release.ReleaseError("checksum mismatch")

        def read_only_cache(_version):
            raise PermissionError("cache is read-only")

        def resolved(_version):
            return "spellotron"

        def missing(_command, check):
            raise FileNotFoundError("spellotron")

        def findings(_command, check):
            return types.SimpleNamespace(returncode=1)

        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(_cli.main([], ensure=failing, run=findings), 2)
            self.assertEqual(_cli.main([], ensure=read_only_cache, run=findings), 2)
            self.assertEqual(_cli.main([], ensure=resolved, run=missing), 2)
        self.assertEqual(_cli.main([], ensure=resolved, run=findings), 1)


if __name__ == "__main__":
    unittest.main()
