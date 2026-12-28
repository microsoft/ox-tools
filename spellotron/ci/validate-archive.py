#!/usr/bin/env python3

import argparse
import stat
import tarfile
import zipfile
from pathlib import PurePosixPath, PureWindowsPath


def safe_path(name: str) -> bool:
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


def validate_tar(path: str) -> set[str]:
    files = set()
    with tarfile.open(path, "r:*") as archive:
        for member in archive.getmembers():
            if not safe_path(member.name):
                raise ValueError(f"unsafe archive member path: {member.name!r}")
            if member.issym() or member.islnk():
                raise ValueError(f"archive links are not permitted: {member.name!r}")
            if not (member.isfile() or member.isdir()):
                raise ValueError(f"unsupported archive member type: {member.name!r}")
            if member.isfile():
                files.add(member.name)
    return files


def validate_zip(path: str) -> set[str]:
    files = set()
    with zipfile.ZipFile(path) as archive:
        for member in archive.infolist():
            if not safe_path(member.filename):
                raise ValueError(f"unsafe archive member path: {member.filename!r}")
            mode = member.external_attr >> 16
            if stat.S_ISLNK(mode):
                raise ValueError(f"archive links are not permitted: {member.filename!r}")
            # Many writers record no Unix file type (only permission bits, or nothing); any type
            # that is recorded must be a regular file or a directory, matching the tar path.
            kind = stat.S_IFMT(mode)
            if kind and kind not in (stat.S_IFREG, stat.S_IFDIR):
                raise ValueError(f"unsupported archive member type: {member.filename!r}")
            # A directory may be marked by its Unix type alone, without the trailing slash.
            if not member.is_dir() and kind != stat.S_IFDIR:
                files.add(member.filename)
    return files


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("archive")
    parser.add_argument("--require", action="append", default=[])
    args = parser.parse_args()

    if zipfile.is_zipfile(args.archive):
        files = validate_zip(args.archive)
    elif tarfile.is_tarfile(args.archive):
        files = validate_tar(args.archive)
    else:
        raise ValueError("archive is neither a supported tar file nor a zip file")

    missing = set(args.require) - files
    if missing:
        raise ValueError(f"archive is missing required regular files: {sorted(missing)!r}")


if __name__ == "__main__":
    main()
