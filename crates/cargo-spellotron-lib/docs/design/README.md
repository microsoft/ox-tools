# Application services

This crate implements the Spellotron application shared by both executables and the
language server. Like the other Spellotron library crates, it is an internal implementation
detail, published only to support the executable crate; its API changes without notice.

The [system design](../../../cargo-spellotron/docs/design/README.md) is authoritative for
the complete application. This layer owns configuration provenance and path overrides,
repository discovery, bounded parallel analysis, findings caches, baselines, report
formats, validated fixes, dictionary/vocabulary installation, and the workspace adapter
used by the LSP server.

Configuration discovery is shared by the CLI and the workspace adapter: the project file and
the Cargo manifest metadata are found by walking up from the starting directory, stopping at
and including the nearest directory that contains `.git`, or at the file-system root outside a
repository. The walk takes its filesystem checks as parameters, so tests exercise the boundary
with in-memory lookups rather than fixtures on disk.
Marker inspection errors stop discovery and are propagated to the caller; they are not treated
as evidence that a directory is outside a repository.

The CLI accepts explicit arguments and a `Host`; `BufferHost` supplies deterministic
output and scripted answers for in-process tests. The `Host` also names the findings cache
directory: hosts without one, including `BufferHost` unless a test supplies a directory, run
without the persistent cache. Findings are committed in path order
regardless of worker scheduling. Exit status distinguishes success, findings, and an
incomplete or invalid run; see the [command guide](../../../cargo-spellotron/docs/CMDLINE.md).

Repository-controlled auxiliary paths are confined to the project. Edits validate source
spans and use staged replacement with destination locks; no failed write should leave a
partial replacement. The `Host` names the directory those locks are kept under: the terminal
uses the user cache directory, and `BufferHost` a directory of its own unless a test supplies
one, so tests never contend with the user's runs. On Windows, word-list additions retry
their insertion intent after native rename errors 5 or 32, keeping one destination lock.
Each attempt re-reads the list and stages a fresh insertion, retaining editor additions
saved during a retry wait rather than republishing stale bytes. Up to ten 10 ms waits
bound requested delay to 100 ms, not native I/O or scheduling time. Exhaustion returns the
final native error; staging, read and sync errors return immediately. Every failed stage
is removed before waiting.

Existing-list publication compares expected bytes immediately before the atomic commit.
A detected conflict or deletion returns an error without overwriting or recreating the
list; initial absence uses exclusive creation, refusing a competing creator. An editor
that already added the word needs no rewrite. The final comparison is not filesystem
compare-and-swap: an editor ignoring the advisory lock can still change the path between
comparison and rename. Generic replacements, streaming writes, and conditional CSV/config
correction saves and rollback remain one-shot and can still fail under reader contention.
Dictionary and vocabulary installs publish
each version into a fresh generation directory and switch to it under a manifest lock that
readers share; the generation an install replaces is kept until the next install, so a reader
that resolved it just before the switch can still read it. Cache entries are replaced by
rename without locking readers, which the standard library permits on Windows by opening files
with delete sharing. Cache corruption is reported and falls back to analysis rather than
suppressing findings.

Workers that need the checker for the same configuration share one build: the first builds it
and the rest wait for its outcome. A failed build is remembered for the life of the profile, so
every caller reports the same error instead of repeating the failing build. This coordination is model-checked with Loom by
the `cargo-spellotron-lib-loom` test target, which runs only when built with `--cfg loom` and the
`loom` feature.

The crate stays one unit rather than splitting into a crate per subsystem. It is plumbing for
one executable, not a reusable API, so a separate crate would offer no reuse; and the
subsystems that could stand alone, such as link checking and the report diff, are small, so
splitting them would save little compile time while adding manifests, coverage gates and
release overhead. A subsystem that grows a second consumer, or becomes a compile-time
bottleneck, should move into its own crate then.

The library graph has no C build or generated grammar. Bundled dictionaries and
corrections retain their own license notices. Configuration tests use test-owned
directories and never the runner's personal configuration.

YAML extraction excludes tags, anchors, and aliases from editable prose.
Only ASCII YAML separators end anchors and shorthand tags.
Verbatim tags extend through their closing `>`.
If a property fills the parser span, extraction treats the scalar as empty.
This keeps empty anchor declarations unchanged and preserves their aliases,
including anchor names that contain Unicode spaces.
