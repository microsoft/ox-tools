# Cargo Ark CLI

Anvil Release Kit (ARK) provides tools for Rust release workflows through `cargo ark`.

## Discover and validate release candidates

From the workspace root with the desired toolchain selected, compare publishable
workspace members with a Git revision and save the complete candidate list:

```sh
cargo ark release-candidates --base HEAD^ --output target/release-candidates.json
cargo ark release-dependencies --candidates target/release-candidates.json --registry crates-io
```

Omit `--output` to print the JSON array. Omit `--base` to use `BASE_REF`, the
CI pull request target, or the default remote branch (`origin/main`, then
`origin/master`). Each candidate is classified as `new`, `compatible`, or
`breaking` based on its version transition, not its API.

`release-dependencies` reads the named file, not stdin. It checks whether the
selected packages build and pass their shipped tests from their `.crate` archives.
Pass the registry selected by your release job as `--registry <NAME>`, such as
`crates-io`. There is no default. Ark packages for that registry and makes the
extracted candidate archives available as patches for that source. Other
dependency sources are unchanged.

An empty array succeeds without running Cargo. For each candidate, Ark runs
tests with all features, with no default features, and without feature flags
(Cargo's default selection). It does not discover candidates or publish packages.

## GitHub release publishing

From the repository root, with the full Git history and tags available, preview
the release notes for a tag:

```sh
cargo ark publish-github-release my-crate-v1.2.0 --dry-run
```

To publish the release, use an authenticated GitHub CLI and specify the target
repository:

```sh
cargo ark publish-github-release my-crate-v1.2.0 --repo owner/name
```

The notes come from commits affecting `crates/<crate>`, not `CHANGELOG.md`.
