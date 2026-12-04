# Cargo Ark

Anvil Release Kit (ARK) provides tools for Rust release workflows through `cargo ark`.

## Release dependency validation

`cargo ark release-dependencies [--temp-dir <DIR>]` reads a JSON array from
standard input. Each entry supplies `name` and `new_version`; other fields are
ignored. Run it from the candidate workspace root with the desired toolchain
selected. An empty array succeeds without preparing scratch or running Cargo.

Repeated entries for the same name and version count as one candidate. Cargo
requires workspace members to have distinct package names, even when their
versions differ, so a report from one workspace snapshot cannot contain
conflicting versions. If a hand-written or combined report lists different
versions for the same name, Ark rejects it and names both versions in the
error.

Ark packages exactly the listed versions together with Cargo's normal package
verification and registry selection. It then runs the tests from each `.crate`
archive separately with `--all-features`, with `--no-default-features`, and with
no feature flags so Cargo enables the package's `default` feature if one exists.
Extracted candidates are available to tests through a crates.io patch; Cargo
resolves remaining dependencies using the workspace's Cargo configuration,
including any existing source overrides. A relative `CARGO_HOME` is resolved
from the directory where Ark was invoked.

Ark extracts archives and writes build outputs to a temporary directory outside
the source workspace. This keeps validation artifacts out of the checkout and
helps catch tests that rely on files present only in the checkout. The optional
`--temp-dir` selects an existing directory as the scratch parent. Ark rejects
a parent that resolves to the workspace or a directory inside it before
attempting creation. If scratch cannot be created, Ark reports the selected
path and the OS error. If the workspace `Cargo.lock` is out of date,
`cargo package` may update it in your checkout.

The command reports errors and exits nonzero if the input is invalid or if
packaging or testing fails. It does not discover candidates or publish crates.

The `cargo_ark` library implements release dependency validation in `check`.
The CLI validates the report with `Candidates::from_report`. For a nonempty
report it passes its current directory to `CargoInvoker::new`. Library callers
pass the workspace root explicitly. The constructor does not search for a
workspace or probe the toolchain. It resolves a relative `CARGO_HOME` against
that root, whether inherited or supplied as a child environment override.
An explicit override takes precedence, including an empty value.
The invoker owns the scratch directory and is consumed by `check`, tying that
directory to one run.

## GitHub release publishing

`cargo ark publish-github-release <tag> [--repo <owner/name>] [--dry-run]`
runs from the repository root and expects a tag of the form
`<crate>-v<major>.<minor>.<patch>`. With full Git history and tags available,
Ark selects the greatest lower version tag for that crate and reads commits
affecting `crates/<crate>` from that tag (exclusive) through the requested tag
(inclusive). If no earlier release tag exists, it uses all matching history
through the requested tag.

Ark groups Conventional Commits by type, puts breaking changes first, skips
test commits, and lists unparseable subjects under Miscellaneous. It prints
the generated notes and uses `gh release create` with the title
`<crate> v<version>` to publish them. Publishing requires `--repo` and an
authenticated GitHub CLI with write access to the target repository.
`--dry-run` prints the notes without invoking `gh`. Invalid tags, absent
crate directories, empty notes, or Git or GitHub CLI failures cause a nonzero
exit. The command doesn't read or write changelogs or publish crate archives.
