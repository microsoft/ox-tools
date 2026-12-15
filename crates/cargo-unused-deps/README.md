<div align="center">
 <img src="./logo.png" alt="Cargo-Unused-Deps Logo" width="96">

# Cargo-Unused-Deps

[![crates.io](https://img.shields.io/crates/v/cargo-unused-deps.svg)](https://crates.io/crates/cargo-unused-deps)
[![docs.rs](https://docs.rs/cargo-unused-deps/badge.svg)](https://docs.rs/cargo-unused-deps)
[![MSRV](https://img.shields.io/crates/msrv/cargo-unused-deps)](https://crates.io/crates/cargo-unused-deps)
[![CI](https://github.com/microsoft/ox-tools/actions/workflows/anvil-scheduled.yml/badge.svg)](https://github.com/microsoft/ox-tools/actions/workflows/anvil-scheduled.yml)
[![Coverage](https://codecov.io/gh/microsoft/ox-tools/graph/badge.svg?token=FCUG0EL5TI)](https://codecov.io/gh/microsoft/ox-tools)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](../../LICENSE)
<a href="../.."><img src="../../logo.svg" alt="This crate was developed as part of the Oxidizer project" width="20"></a>

</div>

A Cargo subcommand that finds unused dependencies.

It answers three questions that usually take two other tools and still leave
a gap:

* **Catalog.** Which `[workspace.dependencies]` entries does no member
  inherit? Entries whose explicit `path` points to a workspace member may
  stay in the catalog without a consumer or an allow-list entry.
* **Unused.** Which declared dependencies did no compiled unit load?
* **Misplaced.** Which `[dependencies]` entries only development units load,
  and therefore deserve a review of their normal scope?

The last two are answered by rustc itself, through the
`unused_crate_dependencies` lint. The checker joins each successful compiler
job and its effective externs to Cargo’s plan. A shared extern can cover more
than one applicable manifest row, but cannot prove those rows are individually
needed. The plain build is the only production witness. Doctests are compiled,
not run, and ignored or expected-failure snippets do not establish use.

## Requirements

Package-level checks require nightly Cargo’s unit graph and nightly rustdoc’s
compile-only test support. With no package selector, the catalog check remains
manifest-only and runs on stable.

## Usage

Run every check across a Cargo workspace:

```bash
cargo +nightly unused-deps --workspace
```

Restrict the compiled evidence the way cargo does, which is what lets an
impact-scoped pipeline pass its own package list straight through:

```bash
cargo +nightly unused-deps --package my-crate --package other-crate
```

Or read the same exact specs from UTF-8 files, one per line:

```bash
cargo +nightly unused-deps --package-file required.packages
```

`--package-file` is repeatable and combines with `--package`, but neither can
be used with `--workspace`. LF and CRLF line endings and one leading UTF-8 BOM
are accepted. Empty lines are ignored; whitespace, comments, glob patterns,
and command-line tokens are not supported. Nonempty whitespace-only files,
missing or unreadable files, invalid UTF-8, and malformed specs fail explicitly.
Paths are relative to the current directory, not `--manifest-path`.
Empty files add no selectors, leaving the
workspace-global catalog check (and `--fix`) active without compiling packages.

Run only the workspace-global catalog check by omitting package selection:

```bash
cargo unused-deps
```

Remove unused catalog entries, preserving workspace-member paths:

```bash
cargo +nightly unused-deps --fix
```

`--manifest-path` points at an explicit workspace root, defaulting to the
`Cargo.toml` in the current directory. A manifest with no `[workspace]` table
declares no catalog, so that check passes with a note while the rest still
run; `--require-workspace` turns it into an error instead.

Package selection scopes the compiled evidence only. The catalog check always
reads every member, because “no member inherits this entry” is only true if
every member was consulted. With no package specs or `--workspace`, no
package is compiled and only that catalog check runs.

### Native evidence

A regular source check uses Cargo’s resolved compiler configuration. With
one explicit Cargo build target, target and host jobs are evaluated separately,
even when the target triple equals the host triple.
For a matrix, run
`--workspace --collect target/native.json --evidence-run <run> --publisher-job <job>`
on each required native host with the same pinned toolchain and checked-out
inputs. Use an ignored output location so published files do not become inputs.
Collection succeeds when it writes an evidence file, even if it observes
unused externs.

The matrix requires identical actual bytes for Git-inventoried files and
`Cargo.lock`, not just equivalent Git text. It checks local source
prerequisites and compile-time environment dependencies reported by rustc.
Only `CARGO_PKG_NAME` and `CARGO_PKG_VERSION` are allowed, and any reported
values must match the owning package in locked Cargo metadata.
`CARGO_MANIFEST_DIR` is a checkout-specific absolute path, not a portable
input. Matrix collection exits with code 2 without publishing evidence if
rustc reports it, including for `include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/data.txt"))`.
Use ordinary checking for such builds. The matrix does not trace runtime
environment reads.
It does not attest ignored files read only during doctest extraction.
Track those files in Git before relying on cross-host reconciliation.
Matrix commands pin `split-debuginfo` for the `dev` and `test` profiles and
their build overrides to the first mode the leg’s rustc target supports:
`off`, `packed`, then `unpacked`. This replaces explicit root profile and
build-override values, but retains more specific package overrides and all
other profile settings. Regular source checks do not apply this pin.

For a regular source check, an environment-selected workspace compiler wrapper
must invoke the supplied compiler with its arguments unchanged. Unset
`RUSTC_WORKSPACE_WRAPPER` or `CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER` if it does
not forward the compiler, as with `clippy-driver`.

On the reconciliation job, pass `--workspace --evidence-run <run>` and, for each
required job, one `--reconcile <path>`, `--require-native <triple>`,
`--require-job <job>` and `--require-checksum <sha256>` in matching order. Obtain
these identities and checksums from the current successful publishers, not from
the evidence files. Reconciliation checks the checkout and does not compile.
Exit codes are 0 for no selected findings, 1 for findings, and 2 for incomplete
or incompatible evidence. Neither matrix mode accepts `--fix`.

## Configuration

A dependency kept on purpose is exempted in the workspace manifest:

```toml
[workspace.metadata.unused-deps]
allowed = ["kept-on-purpose"]

[package.metadata.unused-deps]
allowed = ["package-local-side-effect"]
```

A workspace-level `allowed` name declared by neither the catalog nor any
member is reported as stale without failing the run. The lists are also the
answer for a dependency linked for its side effects and never named – an
allocator or `-sys` shim – where “unused” is literally true and
operationally wrong.

## Fixing

`--fix` covers the catalog only. It replaces the manifest atomically – a
temporary file in the same directory, renamed over the original, carrying the
permissions of the manifest it replaces and following a symlinked manifest to
its target. Before replacement it rechecks workspace membership, the paths
it plans to remove, and every manifest input. A conflict aborts the write.
This narrows but cannot close the final comparison-to-rename race.

Comments on a removed entry are carried to the next surviving entry, which
keeps a group header attached to the group it introduces. A note about one
specific dependency is indistinguishable from such a header, so every move
is reported on stderr: check that carried text still describes the entry it
landed on. Comments that cannot be placed – the removal emptied the table,
or left a trailing survivor with nothing to append to – are reported as
dropped.

Removing a dependency a crate declares is not automated: the evidence is
strong enough to fail a build and ask a human, not strong enough to edit code
paths nobody compiled.

## Installation

```bash
cargo install cargo-unused-deps
```

## Example output

```text
✅ All 70 workspace dependencies in Cargo.toml are inherited by one of 10 members.
❌ Found 1 dependency problem:

  my-crate [dependencies] once_cell: no compiled unit loaded it.
      remove it from [dependencies], or preserve that scope while narrowing where it is declared.
```


<hr/>
<sub>
This crate was developed as part of <a href="../..">The Oxidizer Project</a>. Browse this crate's <a href="https://github.com/microsoft/ox-tools/tree/main/crates/cargo-unused-deps">source code</a>.
</sub>

