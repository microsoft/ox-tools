# cargo-each — Design

> Status: **Draft**.
> Crate name: `cargo-each`.
> Home: `github.com/microsoft/ox-tools`, published to crates.io.

## 1. Problem

Repo tooling frequently needs to run a command **once per selected workspace
member** — or once for a *set* of members — with the selection expressed the way
`cargo build` expresses it (`-p`, `--workspace`, `--exclude`). Today that logic
is hand-rolled in shell, and in `ox-tools` specifically it is duplicated across
around 26 `cargo-anvil` check recipes plus two CI impact steps. Every scoped recipe
re-implements the same chores in PowerShell:

1. **Skip / default preamble.** The `anvil-impact` recipe (cargo-delta) writes a
   per-tier selection to `target/anvil/impact/include_<tier>.txt`. Each check
   reads its tier's file and must special-case an empty tier (`--skip` sentinel
   → exit 0) and a missing/blank file (local run → fall back to `--workspace`),
   then splat the value into the cargo call:
   `@(if ($env:ANVIL_INCLUDE_AFFECTED) { -split $env:ANVIL_INCLUDE_AFFECTED } else { '--workspace' })`.
2. **`@version` stripping.** The impact list carries version-qualified specs
   (`name@version`) to disambiguate like-named transitive deps. Tools that key on
   the bare package name (`cargo semver-checks --package name`,
   `cargo coverage-gate --package name`) need the `@version` stripped back off.
3. **`cargo metadata` filtering.** Several checks must restrict the set by a
   metadata property the impact list does not carry: library-bearing crates
   (external-types, semver-check), coverage opt-outs (llvm-cov), crates that
   depend on `loom` (loom).
4. **Per-package iteration.** Per-manifest tools (external-types, semver-check,
   readme-check) can't take `--package`; the recipe walks a
   name-to-manifest-path map built from `cargo metadata` and invokes the tool once
   per crate.

The same four chores, re-spelled per recipe, are the bulk of the PowerShell in
`checks/`. Two recipes already carry a `TODO(anvil-runner)` noting that a helper
"absorbs the skip/splat preamble" is wanted.

`cargo-each` is that helper: one portable tool that either resolves a
cargo-style package selection (optionally filtered by metadata) or reads JSON
Lines records, then runs a command over the result with placeholder
substitution. Cargo-backed execution runs once per package, once per matching
target, or exactly once for the whole set; record-backed execution filters and
runs once per selected object.

## 2. Goals

1. **Cargo-native selection.** Accept the same selectors as `cargo build`
   (`-p/--package` with glob support, `--workspace`/`--all`, `--exclude`) so the
   flag surface is already familiar and the impact step's `--package name@version`
   output can be consumed verbatim.
2. **Absorb the CI skip/default dance.** A resolved-empty selection is a no-op
   that exits 0 — no `--skip` sentinel in callers. A computed selection can be
   supplied as ordinary `-p` flags or as one Cargo package spec per line in a
   `--package-file`, so callers do not need shell array expansion. cargo-each
   stays agnostic about who produced the file and what the selection means.
3. **Four execution modes.** *per-package* (run the command once per member,
   substituting `{name}`/`{spec}`/`{cargo-spec}`/`{version}`/`{manifest}`) covers per-manifest
   tools; *once* (run the command a single time when the set is non-empty)
   covers workspace-wide tools and single-invocation cargo commands, with a
   `{packages}` placeholder that expands to the cargo selection flags; and
   *per-target* runs once for each Cargo target of requested kinds, preserving
   the package placeholders and adding `{target}`. The workspace-scoped
   `{workspace-rust-version}` placeholder exposes the root compatibility floor
   to commands that provision or validate a shared toolchain. *JSON-record*
   runs once per input object without loading Cargo metadata, filters records
   through Boolean expressions over dotted JSON paths, expands nested string
   fields through `{json:dotted.path}`, and can derive each invocation's
   working directory from a record field.
4. **Small, general filter languages** with `not`, `and`, `or`, and
   parentheses over cargo metadata — target kinds, resolved doctest capability,
   publication state, declared features and dependencies, and
   `metadata:<dotted.key>[=<value>]` for package selection, plus target name,
   required features, and package-owned metadata target lists for per-target
   selection — so bespoke `cargo metadata` filtering in recipes collapses to
   flags.
5. **Bare names for free.** `{name}` yields the un-qualified package name, so
   `@version` stripping disappears from callers even though the input carries it.
6. **Bounded execution.** Per-package, per-target, and JSON-record commands may
   run with a caller-selected concurrency limit and timeout. Defaults remain
   sequential and unbounded for backward compatibility.
7. **Works identically locally and in CI**, on any platform, with no shell
   dialect assumptions. **Open source**: ships from `ox-tools` to crates.io.

## 3. Non-Goals

- **Computing an impact/affected set.** That is cargo-delta's job. `cargo-each`
  consumes a selection; it does not diff git or walk the reverse-dep graph.
- **Replacing domain glue.** semver-check's error-tolerance + advisory-comment
  aggregation, llvm-cov's dual-config instrumentation, and the per-crate readme
  `doc2readme` reconciliation stay in their recipes. `cargo-each` owns only the
  selection → filter → iterate spine those recipes wrap.
- **A general templating engine.** Placeholder substitution is a fixed, small set
  of `{token}` replacements, not an expression language.
- **Tool installation or workflow orchestration.** cargo-each can execute
  `rustup` or another installer when the caller asks it to, but it does not
  decide which tools a repository needs, select binary versus source
  installation, inspect Git, collect coverage, or understand Anvil tiers.
- **Producing JSON input.** The caller owns discovery, compilation, and output
  redirection. cargo-each consumes completed JSON Lines input; it does not add
  a prepare phase or own the producer's command, flags, and environment.
- **A public library API.** `cargo-each` ships as an executable only. Its
  modules are crate-internal (`pub(crate)`), so there is no semver-committed
  library surface, no `check-external-types` obligation, and nothing to consume
  as a dependency — the executable is published to crates.io, the internals are
  not. The logic lives in ordinary crate modules (unit-tested in place) behind a
  thin `main`, not in a reusable library.

## 3a. Prior art

Two existing tools overlap the "iterate workspace members" surface. Neither
covers the selection + metadata-filter + arbitrary-command spine `cargo-each`
needs, so this section records why.

### `cargo-workspaces exec`

[`cargo-workspaces`](https://crates.io/crates/cargo-workspaces) offers
`cargo workspaces exec <cmd>`, which runs a command in each crate directory
(with `--ignore-private` / `--no-bail`). It overlaps the *per-package
iteration* chore but not the parts that motivate `cargo-each`:

- **No cargo-native selection.** `exec` runs over *every* member; it does not
  accept `cargo build`'s selectors (`-p`/`--package` with globs and
  `@version`, `--workspace`, `--exclude`, `default-members`). The whole point
  here is to consume the impact step's `--package name@version …` output
  verbatim — so callers never re-parse or re-filter it.
- **No metadata filter language.** There is no `--filter lib` / `dep:<name>` /
  `metadata:<key>[=<value>]`, which is exactly the bespoke `cargo metadata`
  filtering (§1 chore 3) `cargo-each` collapses into one flag.
- **No selection-aware injection.** There is no `{packages}` once-mode token
  that expands to a single `--workspace` (or an explicit `--package` list) for
  workspace-wide tools, and no `{name}`/`{spec}`/`{manifest}` substitution — so
  the `@version`-stripping chore (§1 chore 2) would remain.
- **No empty-set-as-success contract.** `cargo-each` treats a resolved-empty
  selection as an exit-0 no-op, which is what lets CI recipes drop their
  `--skip`/default preamble (§1 chore 1).

In short, `exec` covers "run this in each crate dir"; `cargo-each` covers
"resolve a cargo-style, metadata-filtered selection (possibly empty) and run a
command over it, once-per-member or once for the set." The extra
`cargo-workspaces` dependency would not remove chores 1–3.

### `cargo-hack`

[`cargo-hack`](https://crates.io/crates/cargo-hack) runs a **cargo
subcommand** across a workspace, and *does* share package selectors
(`-p`/`--package`, `--workspace`, `--exclude`, `--ignore-private`). Its reason
for being, though, is **feature-flag and version-range combinatorics** —
`--each-feature`, `--feature-powerset`, `--version-range`/`--rust-version` — a
matrix explosion `cargo-each` explicitly leaves out (§4 has no feature axis).
The gaps that matter for the ox-tools recipes:

- **Runs cargo subcommands only.** `cargo hack <sub>` forwards to `cargo`;
  it cannot spawn an arbitrary program. The per-manifest tools these recipes
  drive — `check-external-types --manifest-path {manifest}`,
  `cargo-doc2readme`, per-crate scripts — are not `-p`-aware cargo subcommands,
  so `cargo-hack` cannot run them one-per-crate. `cargo-each` spawns any argv.
- **No `{manifest}`/`{name}`/`{spec}` substitution.** With no way to inject a
  member's manifest path or bare name into the command line, the tools above
  (which take `--manifest-path`, not `--package`) can't be targeted per crate.
- **No metadata filter language.** Selection is package + feature based; there
  is no `--filter lib`/`dep:<name>`/`metadata:<key>[=<value>]` over
  `package.metadata` (§1 chore 3).
- **No `{packages}` once-mode / empty-set no-op.** No single-invocation mode
  that injects the resolved selection into one workspace-wide command, and no
  resolved-empty → exit-0 contract for the CI skip/default dance (§1 chores 1–2).

So `cargo-hack` is the tool for "run a cargo subcommand across every
feature/version combination"; `cargo-each` is the tool for "run an *arbitrary*
command over a metadata-filtered cargo selection, with per-member
substitution." The overlap is package iteration; the feature axis and the
arbitrary-command + metadata-filter spine do not overlap.

## 4. CLI surface

### Source-qualified selection and output

`{cargo-spec}` is a per-package/per-target placeholder that copies the selected
member's exact Cargo metadata package ID. IDs are opaque: output never parses
or reconstructs them from a manifest path. `{spec}` and `{packages}` remain
name/version-based.

In once mode, standalone `{cargo-specs}` expands to the same selection flags
as `{packages}`, but explicit `--package` values use each member's
`{cargo-spec}` representation. Both preserve the untouched whole-workspace
`--workspace` fast path and empty-selection no-op. `{packages}` remains
name/version-based for explicit selections.

`--package`, `--package-file`, and `--exclude` automatically accept existing
name/version patterns, exact current-workspace Cargo metadata package IDs,
and the former `file:///...#name@version` source-qualified spelling. All resolve to workspace
members before output expansion, so the input form does not dictate the
output form. A file may mix forms; matches are deduplicated in workspace
member order. Unknown, registry-only, and stale checkout identities fail
rather than falling back to a bare name. Metadata IDs are matched literally,
not parsed or rewritten.

Package-file lines are matched against current workspace metadata IDs before
ordinary selector syntax is validated. An exact opaque ID may therefore contain
spaces or other characters that are invalid in an ordinary name/version
selector; malformed non-ID entries remain errors, including with `--none` or
`--workspace`.

The former spelling is matched using the current member's absolute manifest
directory, name, and version solely for input compatibility. Output always
uses the package ID supplied by Cargo metadata.

All selections resolve against workspace members only, not registry packages or
target names. Existing `-p` and `--package-file` inputs suffice for portable
name/version selections; no cargo-delta dependency or record parser is involved.
Source-qualified identities belong to the current checkout; portable
name/version inputs resolve against its current metadata after relocation.
Discovery preserves inherited Cargo/toolchain
selection; it does not resolve a separate metadata toolchain.

Aggregate `cargo build`/`cargo test` consumers can use ordinary Cargo
`--workspace --exclude ...` selection without cargo-each. Cargo resolves that
selection against workspace members, avoiding registry collisions and
checkout-local selectors. Callers must skip explicitly empty selections:
excluding every member is an error, not a Cargo no-op. `{cargo-specs}` provides
source-qualified aggregate execution without changing legacy placeholders.

```
cargo each [SELECTION | JSON INPUT] [FILTERS] [EXECUTION] -- <COMMAND> [ARG...]
```

Everything after `--` is the command template. `cargo-each` never interprets it
beyond placeholder substitution.

### 4.1 Selection (mirrors `cargo build`)

| Flag | Meaning |
|------|---------|
| `-p`, `--package <SPEC>` | Select a member. Repeatable. `SPEC` is a package name, a `name@version` spec, a Unix glob (`tokio-*`), an exact current-workspace Cargo metadata package ID, or the former `file:///...#name@version` spelling. Forms may be mixed. |
| `--package-file <PATH>` | Read package specs from a UTF-8 file, one spec per nonempty line. A single leading UTF-8 byte-order mark is ignored. Repeatable; specs are unioned with `--package`. A present empty file is an explicit empty selection. |
| `--workspace`, `--all` | Select every workspace member. |
| `--exclude <SPEC>` | Remove a member from the selection (requires `--workspace`). Repeatable. |
| `--none` | Explicitly select zero members. Resolves to an empty set (a no-op, exit 0). |

A package file contains only package specs, not command-line tokens, comments,
an impact-tier name, or policy. `foo@1.2.3` has the same meaning whether it came
from `--package foo@1.2.3` or a file. A missing, unreadable, non-UTF-8, or
malformed file is an error. This keeps cargo-each independent of cargo-delta
while allowing cargo-delta output to be consumed without command substitution.

**Resolution order.** The literal flags resolve to:

1. If `--none` appears anywhere → empty set.
2. Else if `--workspace`/`--all` appears → all members, minus `--exclude`.
3. Else if any direct or file-supplied spec exists → the matching members.
4. Else if at least one `--package-file` was supplied → empty set.
5. Else → `default-members` (exactly like `cargo build`; pass `--workspace`
   for the whole workspace).

A selector that matches no member is an error (same policy as
`cargo-coverage-gate`), so typos fail loudly rather than silently skipping.
An empty package file is different: it is the producer's explicit statement
that the computed set is empty and therefore exits successfully without
running the command.

### 4.2 Filters

`--filter <EXPR>` keeps only members matching the Boolean expression. Repeated
`--filter` expressions are AND-combined. Exclusion uses the same expression
language through the `not` operator. Formally:

```
result = selection
       ∩ all(--filter)
```

Expressions use `not`, `and`, `or`, and parentheses, with conventional
precedence (`not` before `and` before `or`). Operators must be lowercase and
separated from predicates by whitespace or parentheses. A metadata value that
contains whitespace, Boolean operators, or parentheses can be surrounded with double quotes;
inside it, `\"` escapes a quote and `\\` escapes a backslash. The expression
atoms are:

| Predicate | True when the member… |
|-----------|-----------------------|
| `lib` | has a plain `lib` target. Proc-macro, `cdylib`, and `staticlib` crates are **not** matched — the predicate means the plain `lib` target kind only. |
| `bin` | has a `bin` target. |
| `doctest` | has at least one target for which Cargo metadata reports `doctest = true`. |
| `target-kind:<kind>` | has a target whose Cargo metadata kind is `<kind>`; accepted spellings are `lib`, `rlib`, `dylib`, `cdylib`, `staticlib`, `proc-macro`, `bin`, `example`, `test`, `bench`, and `custom-build`. |
| `publishable` | may be published: `package.publish` is absent or names at least one registry. `publish = false` is not publishable. |
| `feature:<name>` | declares the named package feature. |
| `dep:<name>` | lists `<name>` among its dependencies (any kind). |
| `metadata:<dotted.key>` | has `package.metadata.<dotted.key>` present. |
| `metadata:<dotted.key>=<value>` | has `package.metadata.<dotted.key>` equal to `<value>` (numeric compare when both parse as a number, else string compare). |

The `doctest` predicate uses Cargo's resolved capability bit rather than target
kind: `[lib] doctest = false` is excluded, compatible proc-macro and library
crate types remain eligible, and bin-only packages are excluded.

For example:

```
--filter 'publishable and (target-kind:lib or target-kind:proc-macro)'
--filter 'doctest and publishable'
--filter 'not (metadata:ox-gen-readme.disable=true or feature:internal-only)'
```

Filtering runs after package selection and before any target selection. If the
filtered set is empty, `cargo-each` exits 0, exactly like an empty selection.

`--target-filter <EXPR>` uses the exact same Boolean grammar, parser, precedence,
quoting rules, nesting limit, and error style, but a target-specific atom set.
It is repeatable and repeated expressions are AND-combined. Target filtering
runs after package selection, package filtering, and `--each-target` kind
selection, but before plan execution:

| Predicate | True when the current target… |
|-----------|--------------------------------|
| `name:<glob>` | has a name matching the Unix-style glob (`*` and `?`). |
| `required-feature:<name>` | declares `<name>` in Cargo `required-features`. |
| `name-in-metadata:<dotted.key>` | has a name present in the owning package's `package.metadata.<dotted.key>` string array. |

A missing metadata key does not match. A present non-array or an array
containing a non-string is a usage/configuration error before any child command
runs.

For example:

```
--each-target test --target-filter 'required-feature:loom or name:smoke-*'
--each-target example --target-filter 'not name-in-metadata:cargo-each.skip-targets'
```

Package and target expressions share the grammar and Boolean AST implementation
while keeping their atom sets scope-specific. There is no
`--exclude-target-filter`; use `not`.

`--require-target-per-package` adds a plan-wide invariant after package
selection, package filtering, target-kind selection, and target filtering:
every selected package must retain at least one matching target. The complete
selection is validated before execution, so a later failing package prevents
commands for earlier matching packages from starting. Every failing package is
reported in deterministic package order using its canonical `name@version`
identity. An empty selected package set remains a successful no-op. The flag is
generic: callers compose package and target predicates rather than relying on
domain-specific target rules.

### 4.3 Execution

| Flag | Meaning |
|------|---------|
| *(default)* | **per-package**: run `<COMMAND>` once per selected member, in name order, with placeholders substituted. |
| `--once` | **once**: run `<COMMAND>` exactly once when the set is non-empty (skip when empty). Use `{packages}` to inject the selection. |
| `--json-lines <JSONL>` | **JSON-record mode**: parse one JSON object per nonempty line in the provided value and run `<COMMAND>` once per record. Repeatable. Mutually exclusive with Cargo package selection, filters, target/once modes, `--chdir`, `--manifest-path`, and workspace Rust-version behavior. |
| `--json-lines-file <PATH>` | Read JSON records from UTF-8 files instead of command-line values. Repeatable and may be combined with `--json-lines`; inline values are processed first, followed by files in argument order within each source. |
| `--json-filter <EXPR>` | Retain JSON records matching the Boolean expression. Repeatable; expressions are AND-combined. Atoms are dotted paths (present and non-null) or typed scalar equality checks such as `reason=compiler-artifact`, `profile.test=true`, `count=2`, or `name="two words"`. Uses the shared `not` / `and` / `or` / parentheses grammar. Requires JSON input. |
| `--json-work-dir <DOTTED_PATH>` | Run each selected JSON record from the directory named by this string field. Requires JSON input and conflicts with `--json-work-dir-parent`. |
| `--json-work-dir-parent <DOTTED_PATH>` | Run each selected JSON record from the parent directory of the path in this string field. Requires JSON input and conflicts with `--json-work-dir`. |
| `--each-target <KIND>` | **per-target**: run once for each selected member target of `KIND`. Repeatable; kinds are OR-combined and each target runs at most once. Mutually exclusive with `--once`. |
| `--target-filter <EXPR>` | In per-target mode, retain targets matching the target Boolean expression. Repeatable; expressions are AND-combined. Requires `--each-target`. |
| `--require-target-per-package` | In per-target mode, require every selected package to retain at least one target after kind and target filtering. Requires `--each-target`. Reports all failing packages and exits 2 before execution. |
| `--keep-going` | Don't stop at the first failing command; run them all and exit non-zero if any failed. Default is fail-fast (exit with the first failure's code). |
| `--jobs <N\|auto>` | Run at most the positive integer `N` per-package, per-target, or JSON-record commands concurrently. When omitted, the default is exactly `1`. `auto` resolves once during CLI parsing via `std::thread::available_parallelism()`; detection failure is an explicit usage error with no fallback. The effective worker count remains capped by the plan size. With `--once`, resolved values other than `1` are a usage error. |
| `--timeout <DURATION>` | Terminate an invocation's Windows job object or Unix process group when it exceeds the positive duration, such as `30s` or `2m`. Applies independently to every invocation, including `--once`. Unix descendants can escape by starting a new session, so termination is best-effort for those escaped descendants. No timeout by default. |
| `--chdir` | Run each per-package or per-target command from that member's crate root (the directory containing its `Cargo.toml`) instead of the caller's CWD. Combined with `--once` it is a usage error (exit 2). Placeholders stay absolute, so only *relative* args in the command shift to the member dir. |
| `--manifest-path <PATH>` | Workspace root `Cargo.toml`. Defaults to auto-detection from CWD. |
| `--dry-run` | Print the fully-substituted commands that *would* run, one physical line per invocation, without executing. Empty arguments, `--chdir` paths, quotes, backslashes, and control or non-space whitespace characters are escaped for an unambiguous display. |

### 4.4 Placeholders

Substituted inside each `ARG` of the command template:

| Token | Expands to | Mode |
|-------|-----------|------|
| `{name}` | bare package name (`cargo-anvil`) | per-package |
| `{spec}` | `name@version` | per-package |
| `{cargo-spec}` | the member's exact opaque Cargo metadata package ID, copied without reconstruction | per-package |
| `{version}` | package version | per-package |
| `{manifest}` | absolute path to the member's `Cargo.toml` | per-package |
| `{target}` | Cargo target name | per-target |
| `{packages}` | the cargo selection flags for the resolved set: `--workspace` when the whole workspace was selected via `--workspace`/`--all` with no excludes **and no package filters applied**, else `--package name@version …` (one pair per member). Only valid as a standalone `ARG`; it expands to multiple tokens. | once |
| `{cargo-specs}` | the same selection flags and workspace fast path as `{packages}`, but explicit `--package` values use each member's exact Cargo metadata ID. Only valid as a standalone `ARG`. | once |
| `{workspace-rust-version}` | Root `[workspace.package].rust-version`, or root `[package].rust-version` in a single-package repository; empty when the root declaration is absent. | Cargo-backed per-package, per-target, once |
| `{json:dotted.path}` | The nested string field at `dotted.path` in the current JSON object. Missing or non-string referenced fields are errors. Inserted values are not rescanned for placeholder-shaped text. | JSON-record |

Per-target mode accepts all per-package placeholders plus `{target}`. Using a
per-package or per-target token in `--once` mode, `{target}` in per-package
mode, or `{packages}`/`{cargo-specs}` outside `--once` is a usage error.

Substitution scans each template argument once. Text inserted for one
placeholder is never scanned as another placeholder, so literal token-shaped
path components in manifest paths and other replacement values are preserved.

`{workspace-rust-version}` is workspace-scoped rather than tied to one selected
member. An absent root declaration expands to an empty string; without a root
floor there is no member floor to compare or require. When a declaration
exists, cargo-each requires every workspace member to expose a resolved
`rust_version` no newer than the root floor. Missing values, a member requiring
a newer compiler, or a non-Rust semantic version is a configuration error.
Lower member minima are valid. This matches the meaning of one compiler
selected for a complete workspace; it is not a per-package toolchain matrix.
Resolution is lazy: commands that do not contain the placeholder do not read or
validate the root value, and a resolved package plan with no invocations does
not resolve it. Substitution is textual: the empty value does not remove its
argv element or surrounding text, so callers gate commands that require a
declared version.

JSON-record mode does not load Cargo metadata or require a `Cargo.toml`. Each
nonempty input line must be a JSON object. Objects may contain arbitrary JSON
values, but every field referenced by `{json:dotted.path}` or a working-directory
option must exist at that dotted path and be a string in every selected record.
`--json-work-dir-parent` additionally requires the string path to have a parent
directory. Filters run before placeholder and working-directory validation, so
mixed JSON streams can select one record shape without unrelated records
causing type errors. Records preserve source and line order, including
duplicates. All selected records and placeholder references are validated
before any child process is spawned. An empty post-filter record set is a
successful no-op.

Targets run in package-name order and then target-name order. A target matching
more than one requested kind runs once. Target filters do not duplicate
targets. No matching targets is a successful no-op unless
`--require-target-per-package` is set for a nonempty package selection.

## 5. Semantics

- **Exit codes.** `0` when every executed command succeeded *or* the set was
  empty. In fail-fast mode, a command failure returns that command's code, a
  timeout returns `1`, and a post-spawn infrastructure failure (including
  output capture, worker, wait, or termination failure) returns `2`.
  Pre-execution usage/configuration and spawn failures also return `2`. Under
  `--keep-going`, any command, timeout, spawn, or infrastructure failure maps
  the aggregate result to `1`.
- **Empty set is success.** Both an empty selection (`--none`, or an impact
  variable that resolved to nothing) and an empty *filtered* set exit 0 after a
  one-line note to stderr. This is what lets callers drop their `--skip` guards.
- **Per-package target requirements are atomic.**
  `--require-target-per-package` validates the complete post-filter package and
  target selection before any command starts. It reports every package without
  a match as `name@version` in package order and exits 2. Execution controls
  (`--jobs`, `--keep-going`, `--timeout`, and `--chdir`) do not weaken this
  pre-execution invariant.
- **An absent workspace Rust version is an empty value.** A nonempty package
  plan using `{workspace-rust-version}` substitutes `""` when the root manifest
  has no declaration. Malformed TOML and invalid or inconsistent metadata still
  fail before execution.
- **JSON input is strict and shell-free.** Invalid JSON, non-object records,
  malformed JSON placeholders or filter expressions, and missing or
  type-incompatible referenced fields are usage/configuration errors before
  execution. Record values become argv text or working-directory paths
  directly; they are never interpreted by a shell.
- **No shell.** The command is spawned directly (argv, not a shell string), so
  there is no quoting/dialect surface. Placeholder expansion is textual and
  happens before spawn.
- **Bounded concurrency.** Omitting `--jobs` requests exactly one concurrent
  invocation. A positive integer requests that fixed limit; `auto` resolves
  exactly once during CLI parsing to the machine's available parallelism and
  fails explicitly if detection is unavailable. The scheduler caps every
  request by the plan size. With an effective job
  count above one, output from each invocation is buffered and emitted as one
  block in deterministic plan order. Fail-fast stops launching new work after
  the first observed failure and waits for already-running children;
  `--keep-going` launches the complete plan. The final failure is chosen by
  plan order, not scheduler timing. Requested parallelism does not by itself
  select this captured mode: when plan-size capping leaves
  an effective worker count of one, cargo-each uses the sequential path and the
  child inherits standard input, output, and error. With a genuinely parallel
  effective worker count, child standard input is disconnected (`null`) so
  workers cannot race to consume the caller's input; output and error are
  captured for deterministic emission. A worker panic is converted into an
  infrastructure-failure outcome; each worker has a dedicated completion
  channel, so an unexpected exit is observable as disconnection rather than
  leaving the scheduler blocked forever. A worker-thread launch failure is
  represented as an infrastructure outcome at that invocation's plan index,
  so output already collected from earlier invocations is still emitted.
  Parallel work runs in plan-contiguous waves capped by the effective worker
  count. A wave is fully observed, emitted, and dropped before the next wave
  starts, so the number of retained invocation captures is also capped by the
  effective worker count.
  Untimed effective-one execution uses an ordinary child so inherited terminal
  streams, foreground-group behavior, and Ctrl-C delivery match direct command
  execution. It spawns and waits separately; a post-spawn observation failure
  makes one best-effort direct-child termination request before reporting the
  infrastructure failure. Timed and genuinely parallel commands use a Windows
  job or Unix process group. Without `--timeout`, cargo-each observes only the
  launched leader and does not kill ordinary background descendants.
- **Parallel capture uses finite temporary-file snapshots.** Every genuinely
  parallel invocation redirects stdout and stderr directly to separate unique
  temporary files before group spawn; no pipe-reader threads are created. The
  child writer and parent reader are separately reopened so parent seeks cannot
  move a descendant's write position. The parent records each file's current
  length when the leader completes, or immediately after the timeout
  termination request returns.
  Plan-order emission seeks to the beginning and streams exactly that many
  bytes, so memory does not scale with command output and output is not
  intentionally truncated.
  The plan-contiguous wave bound also caps the number of retained capture files.
  A background or escaped descendant can continue and can append through an
  inherited handle; bytes written after finalization are outside the finite
  snapshot. RAII removes cargo-each's directory entry after emission, but an
  untimed descendant that preserves the inherited writer can keep the backing
  storage allocated and continue growing it until that handle closes. The wave
  bound therefore limits cargo-each-owned files, not storage retained by
  preserved descendants. There is no portable way to revoke an inherited file
  handle without terminating that descendant. Capture create, handle-reopen,
  length, seek, or read failures are infrastructure failures.
- **Timeouts terminate jobs or process groups.** A timed-out command is a
  failure. `command-group` creates a job object on Windows and a process group
  on Unix. Both timed streamed and captured execution observe the launched
  leader directly, preserving its exit status even while an ordinary
  background group member remains. The group handle remains available solely
  for deadline termination. At the deadline cargo-each makes one termination
  request for that boundary and returns the timeout result without waiting for
  the operating system to finish process teardown. A failed termination request
  is an infrastructure failure. Unix process groups are not sealed containment:
  a descendant can escape by creating a new session, and process termination is
  asynchronous on every platform, so timeout cleanup is best-effort. On Unix,
  an uncollected timed-out leader may remain as a zombie until cargo-each exits,
  consuming one temporary process-table entry per timed-out invocation.
- **Child executable resolution follows `PATH`.** `cargo-each` explicitly
  copies an inherited `PATH` onto every child command. This is equivalent to
  ordinary inheritance on other platforms and makes Windows resolve a relative
  program from `PATH` before considering an unrelated executable beside
  `cargo-each`. If the parent has no `PATH`, cargo-each leaves it unset.

## 6. How it simplifies cargo-anvil

A planned cargo-anvil adoption can stop parsing impact selections and metadata
by hand, but the examples below are not usable with the current producer yet.
Today it writes `include_<tier>.txt` values containing `--package` tokens or the
`--workspace` / `--skip` sentinels, all of which package-file validation
intentionally rejects. The producer must first change to write one
`name@version` package spec per line under `target/anvil/impact/`, with an empty
file for an empty tier. After that producer change, a cargo-each check can
supply the appropriate file directly and get a successful no-op for an empty
tier. Illustrative planned before/after (the recipe keeps its own setup and
`anvil-impact` dependencies; only the selection spine changes):

**clippy** (affected tier, single invocation):

```powershell
# before
if (-not $env:ANVIL_INCLUDE_AFFECTED) { $env:ANVIL_INCLUDE_AFFECTED = (& just _anvil-impact-include affected) }
if ($env:ANVIL_INCLUDE_AFFECTED -eq '--skip') { exit 0 }
& cargo clippy @(if ($env:ANVIL_INCLUDE_AFFECTED) { -split $env:ANVIL_INCLUDE_AFFECTED } else { '--workspace' }) --all-targets --all-features --locked -- -D warnings
```
```just
# after
cargo each --package-file target/anvil/impact/affected.packages --once -- \
    cargo clippy {packages} --all-targets --all-features --locked -- -D warnings
```

**external-types** (affected tier, per-manifest, lib-only) — the whole
name-to-manifest map, `--workspace` branch, `@version` strip, and iteration loop
collapse to:

```just
cargo each --package-file target/anvil/impact/affected.packages --filter lib -- \
    cargo +{{ rust_nightly_external_types }} check-external-types --manifest-path {manifest}
```

**loom** (affected packages that depend on loom):

```just
cargo each --package-file target/anvil/impact/affected.packages --filter dep:loom -- \
    cargo +{{ rust_nightly }} test --package {cargo-spec} ...
```

**per-target examples** (run each selected example with a timeout):

```just
cargo each --package-file target/anvil/impact/affected.packages \
    --each-target example --timeout 30s -- \
    cargo run --package {cargo-spec} --example {target}
```

Targets can be narrowed with the shared Boolean grammar without adding
one-off target switches:

```just
cargo each --package-file target/anvil/impact/affected.packages \
    --filter feature:loom --each-target test \
    --target-filter required-feature:loom --require-target-per-package -- \
    cargo test --package {spec} --test {target} --features loom
```

Recipes whose only per-tier logic is the skip/splat preamble become one
`cargo each --package-file …` command. Unscoped runs pass `--workspace`
instead; choosing scoped versus unscoped input remains caller policy and is not
encoded into cargo-each.

The setup graph can resolve the optional root value without parsing Cargo TOML
in a shell, then use Just expressions to decide whether an MSRV-only command is
applicable:

```just
set lazy

workspace_rust_version_line := `cargo each --workspace --once --dry-run -- "workspace-rust-version={workspace-rust-version}"`
workspace_rust_version := replace(workspace_rust_version_line, "workspace-rust-version=", "")

install_msrv_command := if workspace_rust_version == "" {
    "# no root MSRV declared"
} else {
    "rustup toolchain install " + workspace_rust_version + " --profile minimal"
}

[private]
install-msrv-if-declared:
    {{ install_msrv_command }}
```

On a cold setup, a parent recipe first installs cargo-each and then invokes this
private recipe in a child Just process. The child boundary ensures the lazy
backtick is evaluated only after cargo-each is available.

A caller can discover records separately and execute one command per JSON line
without loading Cargo metadata:

```text
cargo each --json-lines '{"package":"alpha","test":"fuzz_one"}' -- \
    cargo bolero test --package {json:package} {json:test}
```

A caller can compile test artifacts once, then execute each harness from its
owning package root without rebuilding:

```text
cargo test --workspace --no-run --message-format=json > target/test-artifacts.jsonl
cargo each --json-lines-file target/test-artifacts.jsonl \
    --json-filter 'reason=compiler-artifact and profile.test=true and executable' \
    --json-work-dir-parent manifest_path -- \
    {json:executable}
```

The producer command and redirection stay outside cargo-each. Nested Cargo
fields remain available through ordinary JSON placeholders such as
`{json:target.name}`.

## 7. Rejected alternatives

- **Extend cargo-delta to emit ready-to-run commands.** Couples impact analysis
  to command execution and to anvil's recipe shapes; `cargo-each` stays a
  general, reusable tool with no knowledge of diffs or tiers.
- **A pure `--print` resolver (emit the `--package` list, let the recipe run
  cargo).** Keeps the per-recipe splat/skip shell that is the thing we set out
  to delete. Owning execution (per-package and once) is what removes it.
- **A generic prepare/execute pipeline.** Rejected: it would make cargo-each
  responsible for producer command quoting, environment, failure policy, and
  output redirection. JSON-record mode consumes a completed file and reuses the
  existing executor; preparation remains an explicit preceding command owned
  by the caller.
- **An Anvil-aware selection source.** Rejected: cargo-each does not accept a
  tier name, inspect `ANVIL_IMPACT`, or assume a `target/anvil` layout.
  `--package-file` is deliberately generic: one Cargo package spec per line,
  with an empty file meaning an explicitly empty set.
- **Reuse `cargo xtask`/a justfile function.** Neither is cargo-native selection;
  both re-introduce a shell dialect. A small binary is portable and testable.

## 8. PROPOSED: request-level transient-file cleanup (pending approval)

**This is a design proposal, not an approved or implemented contract.**
Approval is required before any cargo-each implementation or dependent Anvil
adoption. The combined implementation in
[#497](https://github.com/microsoft/ox-tools/pull/497) is parked, not approved;
this proposal does not authorize resuming it.

### Need and ownership

Anvil's mutation-diff recipe runs Git to write a transient diff, runs gamma
with that diff, then removes the file. Just stops on a failed Git or gamma
command, so the final removal line is skipped. A failed campaign can therefore
leave the diff behind. Cleanup must cover ordinary failure without adding a
PowerShell, Bash, or other platform-shell dependency.

Anvil should remain a generator: it can emit a request to an existing native
executor, but should not gain a runtime cleanup engine. The caller still owns
file creation and knows when the file is disposable. cargo-each would receive
only explicit, narrowly scoped deletion authority; it must not discover files
to remove, infer ownership from input paths, or understand mutation campaigns.

### Candidate contract: `--remove-file-after <PATH>`

The candidate is a non-repeatable option naming **one explicit transient
file**. It would be independent of execution mode, without changing behavior
when omitted. This is not a generic finally-command hook or a prepare phase.

- **Request boundary.** After successful CLI parsing accepts the option, retain
  the invoking working directory and finalize the entire request, not each
  package, target, or record. Attempt cleanup once after selection, validation,
  planning, and execution return, including ordinary errors and empty
  selections. Argument-parser failures and help/version exits do not acquire
  deletion authority. Producers remain outside cargo-each; a caller must place
  producer work inside the delegated request if its failures need coverage.
- **Path and authority.** Resolve relative paths against the invoking working
  directory, never a child's `--chdir` or record-derived directory. The caller
  asserts that the named file is disposable for the whole request, even if it
  predates execution or no child starts. Do not implicitly remove package or
  JSON input files. Do not expand globs, traverse directories, or recursively
  delete anything. A directory path is a cleanup error; a symbolic link names
  the link entry, not authority to delete its target.
- **Dry run.** Never delete, including when dry-run planning fails or selects
  nothing. Display the proposed cleanup path as a dry-run action without
  claiming removal occurred.
- **Results.** A missing file is already clean. Other removal errors must
  report the path and cause. Cleanup failure changes an otherwise successful
  request (including an empty selection) to infrastructure exit code `2`.
  If the request already failed, retain its existing exit code and diagnostics
  and additionally report the cleanup error; neither failure hides the other.
- **Limits.** No guarantee after abrupt kill, process abort, or machine loss.
  Finalization does not extend child-lifetime guarantees or terminate preserved
  background descendants; a file still held open may fail removal and must be
  reported rather than silently ignored.

### Is cargo-each the right home?

cargo-each already owns selection and command execution, including early-return
paths, so a single request finalizer could cover both failed and empty requests
portably. Against that fit, deleting a caller-created file expands its lifecycle
responsibility beyond iteration. Review must explicitly approve that transfer
of authority, the request boundary, and the proposed option name.

Alternatives remain open: caller-owned shell `finally`/trap logic expresses the
lifecycle locally but adds a shell dependency; a separate native runner keeps
cargo-each focused but adds another tool for one file; cleanup in gamma would
put deletion of a caller-owned input in the consumer and cannot cover a preceding
Git failure. Retaining the recipe's final removal line does not cover ordinary
failure. This proposal favors the bounded cargo-each option for discussion, not
as a settled choice.

### Acceptance criteria for a separately approved implementation

Focused CLI tests on Windows and Unix must demonstrate removal after success,
child nonzero exit, spawn failure, pre-execution selection/input errors, and
empty package, target, and JSON-record selections. Cover fail-fast and
keep-going results, and verify cleanup happens once after the complete request,
not between children that still need the file.

Verify that dry runs leave an existing file intact on success, error, and empty
selection; missing files succeed; a directory is untouched and produces exit
`2` after an otherwise successful request; and a prior child failure retains
its code and diagnostic alongside that cleanup error. Exercise relative paths
with a changed child directory, paths with spaces and shell metacharacters,
and link-entry removal without modifying the target where supported. Verify
that omitting the option preserves files and that parser/help exits never
delete.

Before any dependent Anvil adoption, a separate recipe-level regression must
show that both Git and gamma failures reach cleanup under the chosen request
boundary, while impact skipping and mutation selection remain unchanged. No
implementation, tests, versions, releases, or Anvil changes are part of this
design-only proposal.
