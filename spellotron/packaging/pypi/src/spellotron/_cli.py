"""The ``spellotron`` console entry point installed by the package."""

from __future__ import annotations

import os
import subprocess
import sys

from . import _release
from ._version import __version__


def _installed_version() -> str:
    """The version of the release to fetch, which is this package's own."""
    try:
        from importlib.metadata import PackageNotFoundError, version

        try:
            return version("spellotron")
        except PackageNotFoundError:
            return __version__
    except ImportError:
        return __version__


def ensure_binary(
    version: str,
    environ: dict[str, str] | None = None,
    checksums: dict | None = None,
) -> str:
    """Return the path to the cached binary, downloading it once if need be.

    ``checksums`` defaults to the digests embedded in this package.
    """
    target, extension = _release.resolve_target()
    cached = _release.cached_binary(version, target, environ)
    if cached.exists() and os.access(cached, os.X_OK):
        return str(cached)

    if checksums is None:
        checksums = _release.embedded_checksums()
    expected = _release.expected_digest(checksums, version, target)
    archive_bytes = _release.download(_release.release_url(version, target, extension))
    _release.verify_checksum(archive_bytes, expected)

    installed = _release.install_atomically(archive_bytes, version, target, extension, environ)
    return str(installed)


# ``spellotron`` reserves exit code 1 for spelling findings; a launcher that cannot run the
# checker reports 2, as the checker itself does when it cannot run.
_CANNOT_RUN = 2


def main(
    argv: list[str] | None = None,
    *,
    ensure=ensure_binary,
    run=subprocess.run,
) -> int:
    """Resolve, cache, and run the ``spellotron`` binary with the given arguments."""
    argv = list(sys.argv[1:] if argv is None else argv)
    try:
        binary = ensure(_installed_version())
    except (_release.ReleaseError, OSError) as error:
        print(f"spellotron: {error}", file=sys.stderr)
        return _CANNOT_RUN

    try:
        completed = run([binary, *argv], check=False)
    except OSError as error:
        print(f"spellotron: {error}", file=sys.stderr)
        return _CANNOT_RUN
    # Mirror the shell convention of 128 + signal number for signal-terminated children.
    code = completed.returncode
    if code < 0:
        return 128 + abs(code)
    return code


if __name__ == "__main__":
    raise SystemExit(main())
