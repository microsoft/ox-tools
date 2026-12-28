#!/usr/bin/env bash
set -euo pipefail

work=$(mktemp -d "${TMPDIR:-/tmp}/spellotron-archive.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/good"
printf '%s\n' binary >"$work/good/spellotron"
tar -czf "$work/good.tar.gz" -C "$work/good" spellotron
python3 spellotron/ci/validate-archive.py "$work/good.tar.gz" --require spellotron

python3 - "$work/traversal.tar.gz" "$work/link.tar.gz" <<'PY'
import io
import sys
import tarfile

traversal, link = sys.argv[1:]
with tarfile.open(traversal, "w:gz") as archive:
    member = tarfile.TarInfo("../spellotron")
    data = b"binary\n"
    member.size = len(data)
    archive.addfile(member, io.BytesIO(data))

with tarfile.open(link, "w:gz") as archive:
    member = tarfile.TarInfo("spellotron")
    member.type = tarfile.SYMTYPE
    member.linkname = "../../outside"
    archive.addfile(member)
PY

if python3 spellotron/ci/validate-archive.py "$work/traversal.tar.gz"; then
  echo "archive traversal was accepted" >&2
  exit 1
fi
if python3 spellotron/ci/validate-archive.py "$work/link.tar.gz"; then
  echo "archive link was accepted" >&2
  exit 1
fi

# The Action validates zip archives on Windows.
python3 - "$work" <<'PY'
import stat
import sys
import zipfile

work = sys.argv[1]


def write(name, members):
    with zipfile.ZipFile(f"{work}/{name}", "w") as archive:
        for filename, mode, data in members:
            info = zipfile.ZipInfo(filename)
            info.external_attr = mode << 16
            archive.writestr(info, data)


write("good.zip", [("spellotron.exe", 0, b"binary\n"), ("README.md", stat.S_IFREG | 0o644, b"readme\n"), ("LICENSE", 0o644, b"license\n")])
write("traversal.zip", [("../spellotron.exe", 0, b"binary\n")])
write("backslash.zip", [("..\\spellotron.exe", 0, b"binary\n")])
write("link.zip", [("spellotron.exe", stat.S_IFLNK | 0o777, b"../../outside")])
write("fifo.zip", [("spellotron.exe", stat.S_IFIFO | 0o644, b"")])
write("directory.zip", [("spellotron.exe", stat.S_IFDIR | 0o755, b"")])
PY

python3 spellotron/ci/validate-archive.py "$work/good.zip" --require spellotron.exe --require README.md
for bad in traversal backslash link fifo; do
  if python3 spellotron/ci/validate-archive.py "$work/$bad.zip" 2>/dev/null; then
    echo "zip archive '$bad' was accepted" >&2
    exit 1
  fi
done
if python3 spellotron/ci/validate-archive.py "$work/directory.zip" --require spellotron.exe 2>/dev/null; then
  echo "a zip directory without a trailing slash satisfied a required file" >&2
  exit 1
fi
if python3 spellotron/ci/validate-archive.py "$work/good.zip" --require spellotron 2>/dev/null; then
  echo "zip archive without the required member was accepted" >&2
  exit 1
fi
