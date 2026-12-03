"""Everything the launcher does apart from actually running the binary.

The functions here have no side effects beyond the filesystem and the network,
take their inputs explicitly, and are what the offline tests exercise: target
resolution, URL construction, verification against the embedded digests, safe archive
extraction, and the atomic cache. The download itself is bounded and retried,
and every archive member is validated before it is written.
"""

from __future__ import annotations

import hashlib
import os
import platform
import stat
import tarfile
import tempfile
import time
import urllib.error
import urllib.request
import zipfile
from pathlib import Path, PurePosixPath, PureWindowsPath

# The eight targets the release workflow builds. A wrapper never has to invent a
# name: it selects one of these and asks GitHub for the matching archive.
#
# Linux hosts always take the static musl build, exactly as the GitHub Action
# does, because it runs on any Linux image however old its C library, so the two
# "gnu" targets are published but never selected here.
RELEASE_TARGETS: dict[str, str] = {
    "x86_64-unknown-linux-gnu": "tar.gz",
    "x86_64-unknown-linux-musl": "tar.gz",
    "aarch64-unknown-linux-gnu": "tar.gz",
    "aarch64-unknown-linux-musl": "tar.gz",
    "x86_64-apple-darwin": "tar.gz",
    "aarch64-apple-darwin": "tar.gz",
    "x86_64-pc-windows-msvc": "zip",
    "aarch64-pc-windows-msvc": "zip",
}

# Host (system, normalized-machine) to the target a wrapper downloads for it.
HOST_TARGETS: dict[tuple[str, str], str] = {
    ("Linux", "x86_64"): "x86_64-unknown-linux-musl",
    ("Linux", "aarch64"): "aarch64-unknown-linux-musl",
    ("Darwin", "x86_64"): "x86_64-apple-darwin",
    ("Darwin", "aarch64"): "aarch64-apple-darwin",
    ("Windows", "x86_64"): "x86_64-pc-windows-msvc",
    ("Windows", "aarch64"): "aarch64-pc-windows-msvc",
}

# Normalizations of the many spellings the same architecture goes by.
_MACHINE_ALIASES: dict[str, str] = {
    "x86_64": "x86_64",
    "amd64": "x86_64",
    "x64": "x86_64",
    "aarch64": "aarch64",
    "arm64": "aarch64",
}

RELEASE_BASE_URL = "https://github.com/microsoft/ox-tools/releases/download"

# A release archive is a binary, a couple of licenses, and a README; a hundred
# mebibytes is far above that and still refuses a hostile or truncated response
# that would otherwise stream forever.
MAX_ARCHIVE_BYTES = 100 * 1024 * 1024

DOWNLOAD_TIMEOUT_SECONDS = 120
DOWNLOAD_ATTEMPTS = 3


class ReleaseError(RuntimeError):
    """A launch could not be completed."""


def normalize_machine(machine: str) -> str:
    """Map a ``platform.machine()`` spelling to the canonical architecture."""
    return _MACHINE_ALIASES.get(machine.lower(), machine.lower())


def resolve_target(
    system: str | None = None,
    machine: str | None = None,
) -> tuple[str, str]:
    """Return the ``(target, extension)`` the host downloads.

    Raises :class:`ReleaseError` for a platform the project publishes no binary
    for, naming it rather than failing obscurely later.
    """
    system = system if system is not None else platform.system()
    machine = machine if machine is not None else platform.machine()
    key = (system, normalize_machine(machine))
    target = HOST_TARGETS.get(key)
    if target is None:
        raise ReleaseError(
            f"spellotron publishes no binary for {system}/{machine}"
        )
    return target, RELEASE_TARGETS[target]


def executable_name(target: str) -> str:
    """The name of the extracted binary for a target."""
    return "spellotron.exe" if target.endswith("-pc-windows-msvc") else "spellotron"


def archive_name(target: str, extension: str) -> str:
    """The published archive file name for a target."""
    return f"spellotron-{target}.{extension}"


def release_url(version: str, target: str, extension: str) -> str:
    """The archive URL for a version and target."""
    return f"{RELEASE_BASE_URL}/cargo-spellotron-v{version}/{archive_name(target, extension)}"


def embedded_checksums() -> dict | None:
    """The archive digests the release workflow embedded when it published this package.

    They are taken from the archives whose attestations the workflow has just
    verified. The launcher trusts only these, never a sidecar fetched from the
    release page beside the archive it describes. A checkout of the source has
    none.
    """
    try:
        from . import _checksums
    except ImportError:
        return None
    return _checksums.CHECKSUMS


def expected_digest(checksums: dict | None, version: str, target: str) -> str:
    """The embedded digest of ``target``'s archive for release ``version``."""
    if not checksums:
        raise ReleaseError("this package carries no release checksums; install it from PyPI")
    if checksums.get("version") != version:
        raise ReleaseError(
            f"this package carries checksums for release {checksums.get('version')}, not {version}"
        )
    digest = (checksums.get("archives") or {}).get(target)
    if (
        not isinstance(digest, str)
        or len(digest) != 64
        or any(character not in "0123456789abcdef" for character in digest)
    ):
        raise ReleaseError(f"this package carries no checksum for {target}")
    return digest


def verify_checksum(data: bytes, expected: str) -> None:
    """Raise unless ``data`` hashes to ``expected``."""
    actual = hashlib.sha256(data).hexdigest()
    if actual != expected:
        raise ReleaseError(
            "release archive failed checksum verification: "
            f"expected {expected}, got {actual}"
        )


def _safe_member(name: str) -> bool:
    posix = PurePosixPath(name)
    windows = PureWindowsPath(name)
    return (
        bool(name)
        and "\\" not in name
        and not posix.is_absolute()
        and not windows.is_absolute()
        and not windows.drive
        and ".." not in posix.parts
    )


def extract_binary(archive_path: Path, target: str, destination: Path) -> Path:
    """Extract just the ``spellotron`` binary from a validated archive.

    Every member is checked for a traversal path or a link before anything is
    written, the same rules the release archive validator enforces, so a hostile
    archive cannot escape ``destination`` even though the checksum already
    established the bytes are the ones GitHub published.
    """
    wanted = executable_name(target)
    destination.mkdir(parents=True, exist_ok=True)
    output = destination / wanted

    if zipfile.is_zipfile(archive_path):
        with zipfile.ZipFile(archive_path) as archive:
            for member in archive.infolist():
                if not _safe_member(member.filename):
                    raise ReleaseError(f"unsafe archive member: {member.filename!r}")
                mode = member.external_attr >> 16
                if stat.S_ISLNK(mode):
                    raise ReleaseError(f"archive links are not permitted: {member.filename!r}")
            if wanted not in archive.namelist():
                raise ReleaseError(f"archive is missing {wanted!r}")
            with archive.open(wanted) as source, open(output, "wb") as sink:
                sink.write(source.read())
    elif tarfile.is_tarfile(archive_path):
        with tarfile.open(archive_path, "r:*") as archive:
            members = archive.getmembers()
            for member in members:
                if not _safe_member(member.name):
                    raise ReleaseError(f"unsafe archive member: {member.name!r}")
                if member.issym() or member.islnk():
                    raise ReleaseError(f"archive links are not permitted: {member.name!r}")
                if not (member.isfile() or member.isdir()):
                    raise ReleaseError(f"unsupported archive member: {member.name!r}")
            found = next((member for member in members if member.name == wanted), None)
            if found is None:
                raise ReleaseError(f"archive is missing {wanted!r}")
            source = archive.extractfile(found)
            if source is None:
                raise ReleaseError(f"archive is missing {wanted!r}")
            with source, open(output, "wb") as sink:
                sink.write(source.read())
    else:
        raise ReleaseError("release archive is neither a tar nor a zip file")

    output.chmod(output.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return output


def download(url: str, *, opener=urllib.request.urlopen) -> bytes:
    """Fetch a URL with a timeout, bounded size, and a few retries.

    A truncated or oversized response is refused rather than buffered without
    limit, and transient failures are retried with a short backoff before the
    launch gives up.
    """
    last: Exception | None = None
    for attempt in range(DOWNLOAD_ATTEMPTS):
        try:
            request = urllib.request.Request(url, headers={"User-Agent": "spellotron-pypi"})
            with opener(request, timeout=DOWNLOAD_TIMEOUT_SECONDS) as response:
                length = response.headers.get("Content-Length")
                if length is not None and int(length) > MAX_ARCHIVE_BYTES:
                    raise ReleaseError(f"release archive at {url} is larger than allowed")
                data = response.read(MAX_ARCHIVE_BYTES + 1)
            if len(data) > MAX_ARCHIVE_BYTES:
                raise ReleaseError(f"release archive at {url} is larger than allowed")
            return data
        except (urllib.error.URLError, TimeoutError, ConnectionError) as error:
            last = error
            if attempt + 1 < DOWNLOAD_ATTEMPTS:
                time.sleep(2 * (attempt + 1))
    raise ReleaseError(f"could not download {url}: {last}")


def cache_root(environ: dict[str, str] | None = None) -> Path:
    """The directory cached binaries live under, honoring the usual overrides."""
    environ = environ if environ is not None else dict(os.environ)
    override = environ.get("SPELLOTRON_CACHE_DIR")
    if override:
        return Path(override)
    if platform.system() == "Windows":
        base = environ.get("LOCALAPPDATA")
        if base:
            return Path(base) / "spellotron" / "cache"
        return Path.home() / "AppData" / "Local" / "spellotron" / "cache"
    xdg = environ.get("XDG_CACHE_HOME")
    if xdg:
        return Path(xdg) / "spellotron"
    return Path.home() / ".cache" / "spellotron"


def cached_binary(version: str, target: str, environ: dict[str, str] | None = None) -> Path:
    """Where the binary for a version and target is cached."""
    return cache_root(environ) / version / target / executable_name(target)


def install_atomically(archive_bytes: bytes, version: str, target: str, extension: str,
                       environ: dict[str, str] | None = None) -> Path:
    """Verify already-downloaded bytes, extract, and publish to the cache atomically.

    The bytes are unpacked into a private temporary directory beside the cache
    slot and only then renamed into place, so a run that dies mid-install leaves
    no half-written binary behind and a concurrent run sees either the old state
    or the finished one.
    """
    final = cached_binary(version, target, environ)
    final.parent.mkdir(parents=True, exist_ok=True)

    staging = Path(tempfile.mkdtemp(prefix=".spellotron-", dir=final.parent))
    try:
        archive_path = staging / archive_name(target, extension)
        archive_path.write_bytes(archive_bytes)
        extracted = extract_binary(archive_path, target, staging)
        os.replace(extracted, final)
        final.chmod(final.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    finally:
        _remove_tree(staging)
    return final


def _remove_tree(path: Path) -> None:
    import shutil

    shutil.rmtree(path, ignore_errors=True)
