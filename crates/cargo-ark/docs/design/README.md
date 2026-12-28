# Cargo Ark

Anvil Release Kit (ARK) provides tools for Rust release workflows through `cargo ark`.

## Release candidate discovery

`cargo ark release-candidates [--base <REV>] [--output <FILE>]` compares the
working tree (including saved, uncommitted changes) with one exact Git commit,
not a merge base. The baseline is the first of `--base`, `BASE_REF`, the Azure
PR target (`SYSTEM_PULLREQUEST_TARGETBRANCH`), or the GitHub PR target
(`GITHUB_BASE_REF`). PR target branches refer to `origin`. Outside a PR, Ark
uses `origin/main`, or `origin/master` if `origin/main` is absent. It does not
fetch missing history.

Ark reads effective Cargo workspace metadata with `--no-deps --locked` in both
trees using the current toolchain. A nonempty relative `CARGO_HOME` is resolved
from the invocation directory and used in both trees. The baseline checkout is
temporary and detached, with Git LFS smudging disabled. A workspace manifest
absent at the same checkout-relative path means the workspace is new, even if
a file occupied a parent directory's path at the baseline. A manifest that
exists but cannot be loaded is an error. Discovery and cleanup must both
succeed before Ark emits a report.

Packages are matched by exact name, even if they moved. Only current
publishable members (including named-registry packages) are eligible. The JSON
report is an array of records with `name`, workspace-relative `manifest_path`
(using `/`), `old_version`, `new_version`, and `classification`:

| Version transition | Result |
| --- | --- |
| Name absent at baseline | `new`, with `old_version: null` |
| Equal except for build metadata | Omitted |
| Changed, with a prerelease on either side (even a decrease) | `breaking` |
| Stable decrease | Error naming the package, versions, and baseline |
| Stable major increase, minor increase under `0.x`, or patch increase under `0.0.x` | `breaking` |
| Other stable increase | `compatible` |

This classifies version declarations, not API compatibility, registry state,
or code impact. Enabling publishing alone does not qualify a package.
By default the full report goes to stdout. `--output` writes it to a file
instead, replacing any previous report even when the new result is `[]`.
Checks can share that file without running discovery again.

## Release dependency validation

`cargo ark release-dependencies --candidates <FILE> --registry <NAME> [--temp-dir <DIR>]` reads
the specified JSON array. Each entry supplies `name` and `new_version`; other
fields are ignored. Run it from the candidate workspace root with the desired
toolchain selected. A missing or invalid file is an error, not a request to
rediscover candidates or read stdin. An empty array succeeds without preparing
scratch or running Cargo.

Repeated entries for the same name and version count as one candidate. Cargo
requires workspace members to have distinct package names, even when their
versions differ, so a report from one workspace snapshot cannot contain
conflicting versions. If a hand-written or combined report lists different
versions for the same name, Ark rejects it and names both versions in the
error.

The caller specifies the release job's registry explicitly so packaging and
archive tests target the same registry without Ark inferring Cargo's default.
With `cargo package --registry <NAME>`, Ark packages exactly the listed versions
together and Cargo checks each candidate's `publish` allowlist. Cargo makes the
newly built peer archives available under that registry during packaging. If a
dependency names another registry and no version meeting its requirement is
available there, packaging fails before Ark runs any tests. If a matching
version is available there, Cargo can use that copy instead.

Ark tests each `.crate` archive with `--all-features`, with
`--no-default-features`, and with no feature flags so Cargo enables the
package's `default` feature if one exists. All runs use one shared
`[patch.<NAME>]` table pointing to the extracted candidate archives. The
patch affects only dependencies from that source. Cargo uses the workspace's
Cargo configuration, including source replacements such as a crates.io mirror,
to resolve remaining dependencies. A relative `CARGO_HOME` is resolved from
the directory where Ark was invoked.

Ark extracts archives and writes build outputs to a temporary directory outside
the source workspace. This keeps validation artifacts out of the checkout and
helps catch tests that rely on files present only in the checkout. The optional
`--temp-dir` selects an existing directory as the scratch parent. By default
both commands use `RUNNER_TEMP`, then `AGENT_TEMPDIRECTORY`, then system temp.
Archive validation rejects a parent that resolves to the workspace or a
directory inside it before attempting creation. If scratch cannot be created, Ark reports the selected
path and the OS error. If the workspace `Cargo.lock` is out of date,
`cargo package` may update it in your checkout.

The command reports errors and exits nonzero if the input is invalid or if
packaging or testing fails. It does not discover candidates or publish crates.

The `cargo_ark` library implements release dependency validation in `check`.
The CLI validates the report with `Candidates::from_report`. For a nonempty
report it passes its current directory to `CargoInvoker::new` and the registry
name to `check`. Library callers pass both the workspace root and the registry
explicitly. The constructor does not search for a workspace or probe the
toolchain. It resolves a relative `CARGO_HOME` against that root, whether
inherited or supplied as a child environment override.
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
test commits, and lists unparseable subjects under Miscellaneous. Ark quotes
all `BREAKING CHANGE:` and `BREAKING-CHANGE:` footer explanations beneath
their commit's subject, separating multiple explanations with a paragraph
break. Commits without these footers keep only the subject. It prints
the generated notes and uses `gh release create` with the title
`<crate> v<version>` to publish them. Publishing requires `--repo` and an
authenticated GitHub CLI with write access to the target repository.
`--dry-run` prints the notes without invoking `gh`. Invalid tags, absent
crate directories, empty notes, or Git or GitHub CLI failures cause a nonzero
exit. The command doesn't read or write changelogs or publish crate archives.
