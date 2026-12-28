"""Python launcher for the ``spellotron`` spell checker.

Installing this package does not compile anything and pulls in no runtime
dependencies. The first time the ``spellotron`` command runs it downloads the
GitHub release archive built for the host platform, checks it against the
SHA-256 digest embedded in this package, unpacks the ``spellotron`` binary into a
per-user cache, and runs it. Every later run finds the cached binary and skips
the download.

The version of this package is the version of the release it fetches: the
:mod:`spellotron` on PyPI and the ``spellotron`` on GitHub Releases always move
together.
"""

from ._version import __version__

__all__ = ["__version__"]
