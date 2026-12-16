# cargo-unused-deps — Design

> Crate name: `cargo-unused-deps`.
> Home: `github.com/microsoft/ox-tools`, published to crates.io.
>
> Built: the catalog check with `--fix`, the unused and misplaced checks from
> compile evidence, doctest evidence through the shim, package selection, and the
> allow-list. Removing or moving package declarations remains deliberately manual.

## Compiler-edge evidence

The source check joins successful rustc processes to the selected jobs in Cargo's
unit graph and to the compiler artifacts that supply each extern. It compares
the number of jobs in each equivalent plan bucket and identifies development
compilations from the bound artifact's `profile.test` and Cargo target kinds.
For check and build jobs that otherwise look alike, the compiler's recorded
emissions distinguish metadata-only checks from linking builds. An extern's
mode can only be witnessed by the compiler invocation that produced its
artifact, not by the filename or by the consumer's emissions.

If several full jobs still match and their planned consumer panic strategies
differ, the check can distinguish them using the output-bound compiler's
`-C panic` or `--codegen panic` option. Only `abort` and `unwind` are
supported, and repeated options must agree. An absent option supports
`unwind` only when the job's own compile-kind cfg probe reports a unique
`panic="unwind"`; an abort or unknown default cannot distinguish jobs.
Matrix collection uses the publisher's native cfg for this purpose. A
single match needs no panic check, and an unresolved ambiguity still fails.
Full job identities and their multiplicities are retained.

Cargo stdout can also contain plain text, such as output from a procedural
macro. Both check and doctest collection skip non-JSON lines and JSON messages
without a top-level `reason` of `"compiler-artifact"`. Messages identified as
compiler artifacts must decode successfully, and missing artifact joins still
fail evidence collection.

Rustc stderr and rustdoc suite stdout are separate line-oriented protocols.
The former recognizes top-level `$message_type` records; the latter recognizes
top-level `suite` and `test` types and validates any record with both `type` and
`event`. Other lines, including procedural macro output and unrelated JSON,
provide no evidence. Malformed lines whose first key canonically identifies a
protocol record still fail, as do missing artifact joins or suite completions.
The checker does not recover records spliced onto a noise line, or authenticate
protocol records that procedural macros could emit indistinguishably.

Repeated `--extern` options for one alias describe one local compiler slot.
Every distinct explicit path must resolve to an output of the same Cargo
artifact record, which must match the planned producer. Pathless occurrences
cannot replace that proof, and an unindexed output or a different record
cannot be ignored. The effective modifiers follow rustc: `priv`, `nounused`,
and `force` apply if present on any occurrence, while `noprelude` applies only
if present on every occurrence. Each `noprelude` occurrence requires an
explicit path on that occurrence or an earlier one. The checker still rejects
effective `force` and publishes neither the paths nor a path representative.
Test compilation and an actual `--test` harness are separate observation facts:
`harness = false` library and binary tests still receive dev-dependencies.
Harness coverage continues to require the actual `--test` invocations requested
by the target's own manifest options, not another target sharing its source.
It does not deduce use by subtracting Cargo warning counts from artifact counts.

Target sources normally use package-relative identities. A source shared elsewhere
inside the workspace uses a `workspace:`-prefixed workspace-relative identity.
Native checking also permits sources and path dependencies outside the workspace,
using local absolute source identities when needed; portable matrix collection
rejects sources outside both the package and workspace boundaries. Explicit
dependency renames, including a `package` entry equal to the declaration key,
use Cargo's rename metadata rather than the producer library's name.

A slot can cover multiple manifest declarations only where they are applicable
to the same consumer and resolve to the same direct producer and extern alias.
For example, a test may receive one extern for a normal declaration and a
target-specific dev declaration that adds features. That test cannot establish
which declaration was necessary. The independent plain build observes only the
normal obligation in its own configuration; an ordinary build from the
all-targets phase cannot substitute for it. Inactive declarations do not vote.
Rustdoc runs compile-only; ignored and compile-fail tests do not establish use.

Both Cargo checks still run for packages with only integration tests or
examples. Plain coverage follows the selected production roots in the
independently generated Cargo plan rather than requiring one production
consumer per selected package. Only a valid plain graph with zero roots and
units, consistent with selected targets and feature requirements, permits
empty evidence, and only with zero jobs, observations and harness rows.
Collection and reconciliation use their local Cargo recipe, not an empty
published phase, as authority. All-targets coverage is still required. A
development dependency used by an integration test or example counts as used;
an all-targets ordinary compile does not substitute for plain or development
evidence.

Ordinary checking uses Cargo's own target-info probes from the unit-graph
planning invocation, rather than assembling rustflags or fingerprinting the
checker. The probe reader consumes the supported crate types' filenames and
sysroot before looking for the delimiter after the split debug info, so a Unix binary
filename equal to the delimiter cannot be mistaken for the start of cfg.
Cargo resolves included configuration, environment settings,
target-specific flags and outer wrappers. With one explicit build target,
declarations are evaluated using the consumer job's host or target cfg, even
when the explicit target triple equals the host triple. Missing platform
evidence is an operational error.

Matrix collection records the source fingerprint, locked inputs, selected scope,
native identity, plan, and observed slots. Reconciliation requires explicitly
named current-run jobs, files, checksums and triples; it does not recompile or
infer missing legs. Before judging, it independently queries locked Cargo unit
graphs in the verifier's checkout and compares job multiplicities, harness
obligations, and doctest targets and jobs. The all-targets graph and manifest
determine the requested harness count. For an otherwise ambiguous harness with
distinct panic strategies, collection and reconciliation also plan `cargo
check --tests --benches` with the same selectors and profile pins. A manifest-
enabled test or bench root must identify exactly one role-compatible full job;
transitive units cannot identify a harness. An actual or published harness in
a different job bucket is rejected even if the counts agree. Reconciliation
compares the published plan and observations without replaying rustc arguments.
An explicit-target graph still uses
the verifier's host for host jobs; only build-dependencies affect build-script
host units, while normal dependencies affect host-built libraries and proc macros.
If platform-dependent host edges make that projection ambiguous, reconciliation
fails operationally. Collection and each independent verification select the
first supported `split-debuginfo` mode (`off`, `packed`, then `unpacked`) using
the selected Cargo's rustc for the leg's target, not the verifier's host.
Both compile and planning commands pin that mode in `dev` and `test` and their
build overrides, including for doctests. The pin replaces explicit root profile
and build-override values; more specific package overrides and all other
profile fields are retained. The complete planned profile must still match.
Ordinary checking does not query or pin the mode. Cargo plans the
rustdoc jobs, not their individual compiler launches. Launch and completion
coverage comes from the successful publisher's compile-only rustdoc suite.
A checksum detects a mismatch with the trusted publisher's artifact; it does
not authenticate an untrusted compiler or job. See the crate usage
documentation for the commands.

The portable recipe attests one rustflags vector per native context.
Matrix collection checks the publisher's host, and reconciliation checks
both its actual host and each publisher's native context, even when every
leg is foreign to the verifier. Generic and matching-triple Cargo host
rustflags declarations, including environment settings Cargo consumes,
must each match the attested vector and satisfy the same flag allowlist.
The guard also rejects incompatible declarations that Cargo would shadow
and combinations it cannot attest. When Cargo's effective native mode takes
host flags only from host configuration, the selected vector must match even
when it is empty: an existing matching-triple table replaces the generic
table, and a table with no flags does not inherit them. With host
configuration disabled that mode supplies no host flags. Native invocations
that share target flags with host units do not require a separate host flag
declaration. Rejection is an operational error before publication or a matrix
verdict. The recipe also rejects nonempty `CARGO_BUILD_RUSTC` selectors,
even when they name the same compiler, and retains `RUSTC` for selecting the
attested compiler. The recipe rejects build-script override tables for the native
target, even if a table is empty. If the selected rustflags source is the
native target or `build`, the recipe rejects simultaneous file and environment
settings for that key: Cargo combines them. Higher-priority sources still take
precedence. Nonempty target-specific rustdoc flags from the environment, like
other rustdoc flag overrides, are not attested. Ordinary checking leaves
these settings under Cargo's control.

The matrix fingerprints the actual bytes of Git-inventoried files and
`Cargo.lock`. All legs and the verifier need identical inventoried bytes, not
just equivalent Git text (such as LF and CRLF variants).
Both collection and reconciliation require every local package manifest in
locked Cargo metadata to belong to the Git inventory, including manifests of
unselected packages and packages with no compiler capture. Ordinary checking
does not require a Git inventory.

The matrix does not attest ignored files read only during doctest extraction.
Track those files in Git before relying on cross-host reconciliation.
Collection checks rustc dep-info from both Cargo phases and from compilation
of each successful doctest snippet. Files generated in `OUT_DIR` and ignored
files included by those invocations are not eligible as matrix inputs; use
ordinary checking for those builds. This check is not a trace of arbitrary
filesystem reads by build scripts or procedural macros.
Rustc's dep-info environment records are checked separately from file
prerequisites. Only `CARGO_PKG_NAME` and `CARGO_PKG_VERSION` are allowed. If an
allowed key is recorded, its value must be present and match the owning
package's locked Cargo metadata, and the manifest must be in the Git inventory
or belong to a bound external package. Other keys are rejected even when unset
or empty. In particular, `CARGO_MANIFEST_DIR` is a checkout-specific absolute
path. Inventory membership identifies and fingerprints the manifest file, not
the absolute path supplied to the compiler. No environment records enter a
portable leg.

Unsupported or mismatched records make collection exit with code 2 before
publishing evidence. This applies to compiler units including build scripts and
to successful doctest snippets. Use ordinary checking for builds that rely on
other compile-time keys, including
`include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/data.txt"))`.
This check covers only compile-time reads reported by rustc; it does not trace
runtime environment reads or prove that a build is hermetic.

Collection rejects evidence larger than the reader's 128 MiB limit (including
the final newline) before publication.

The sections below retain the original investigation and design rationale.
Descriptions of target-level counters and their decision rules are historical.

## 1. Problem

"Is this dependency actually used?" currently takes two tools, and neither answers it
alone — while one part of the question has no tool at all:

| Tool | Answers | Blind to |
|------|---------|----------|
| `cargo udeps` | Does rustc load this dependency when the crate is built? | Anything not compiled: doctests, target kinds it was not told to build, other platforms and feature selections |
| `cargo machete` | Does this dependency's name appear in the crate's source text? | Uses that never name the crate — macro-generated paths; and *where* the name appeared, so it cannot tell a library use from a test use |
| *(nothing)* | Does any member inherit this `[workspace.dependencies]` entry? | — |

They are not two views of one question; they are different questions with different
*mechanisms*, and each mechanism's blind spot is the other's strength. Running both is
the current answer, and it is a poor one: two installs, two pins, two configuration
dialects, two ignore lists, and an operator left to reconcile reports that disagree by
construction — with the catalog gap still uncovered. In this repository that gap let 48
stale `[workspace.dependencies]` entries accumulate with `udeps` green throughout.

The disagreements are not noise, and — importantly — they are not all false positives
either. A dependency used only through a macro expansion is "unused" to machete and
"used" to udeps: machete is simply wrong. But a dependency declared unconditionally
and used only under `#[cfg(target_os = "macos")]` is "used" to machete and "unused" to
udeps on a Linux runner, and there **udeps is right**: the declaration should have
been `[target.'cfg(target_os = "macos")'.dependencies]`. Treating that report as noise
to be suppressed is how an unconditional dependency stays in every platform's build
graph forever.

The insight this crate is built on: **the mechanisms disagree in structured ways, and
the structure of a disagreement is itself information.** One tool holding the evidence
can say *which* kind of problem it found — dead dependency, wrong section, missing
platform gate, missing feature gate — where two tools shouting past each other can only
say "unused" and "used".

## 2. Mechanisms

The design turns on how each tool actually decides, so the mechanisms are stated
precisely rather than by reputation.

### `cargo udeps` — the tool this replaces

Runs the build through cargo's own library and, for each unit, scans rustc's `.d`
dep-info for the dependency *artifacts* rustc opened, matched by filename — which its
own source calls "obviously only a stupid heuristic". Those artifact entries appear
only under rustc's `-Z binary-dep-depinfo` (a plain build's dep-info lists source files
alone), and driving cargo as a library is unstable too: together, that is the whole of
its nightly requirement.

The evidence is sound for what was compiled, which is also its limit — one platform,
one feature selection, and only the target kinds the invocation asked for. Two
consequences shape the check that replaces it: doctests are never analyzed, and this
repository must run udeps **twice**, because the default-targets run is the only one
that reveals a `[dependencies]` entry used solely by tests while the `--all-targets`
run is the only one that compiles dev-dependencies at all.

In the pinned implementation, `cargo udeps` [adds names from each compiled unit's
dep-info to package-level used sets](https://github.com/est31/cargo-udeps/blob/354ce235b6a527cdb72cf6aefb1fcb4b5dbad07c/src/lib.rs#L325-L425),
with a shared set for normal and dev use, then [reports in-scope declarations missing
from the corresponding set](https://github.com/est31/cargo-udeps/blob/354ce235b6a527cdb72cf6aefb1fcb4b5dbad07c/src/lib.rs#L442-L489).
This records positive evidence across compiled units, but does not itself give a
placement verdict separating production from development use.

### `cargo machete` — source-name matching

The pinned implementation [collects Rust source paths](https://github.com/bnjbvr/cargo-machete/blob/7d7573b38639377975862d2a1460b9fcb8055199/src/search_unused.rs#L160-L205),
[maps declaration keys to crate names and searches the paths](https://github.com/bnjbvr/cargo-machete/blob/7d7573b38639377975862d2a1460b9fcb8055199/src/search_unused.rs#L457-L588),
and [treats the absence of a name match as unused unless ignored](https://github.com/bnjbvr/cargo-machete/blob/7d7573b38639377975862d2a1460b9fcb8055199/src/search_unused.rs#L377-L419).
A source match does not distinguish whether a re-export was compiled in the
feature-enabled member or absent from a featureless build-dependency unit. These
comparisons describe the evidence each tool uses, not the result of running either
on this resolver split.

### `unused_crate_dependencies` — what rustc says on stable

rustc answers the same question directly, as a lint, with no dep-info parsing and no
filename heuristics. On **stable** 1.93.1, `RUSTFLAGS=-W unused_crate_dependencies`
with an ordinary `cargo check --all-targets --message-format=json` yields:

```
[main/lib]  extern crate `unused`  is unused in crate `main`
[main/lib]  extern crate `devonly` is unused in crate `main`
[it/test]   extern crate `unused`  is unused in crate `it`
[it/test]   extern crate `used`    is unused in crate `it`
```

The output is **per compilation unit**, which is a feature rather than noise: a
dependency is unused only when every unit that had it in scope said so. `devonly` is a
dev-dependency the lib never uses but the integration test does; `used` is the reverse.
Aggregating "used" across units leaves exactly `unused`.

This is the mechanism udeps has contemplated and not adopted
([cargo-udeps#70](https://github.com/est31/cargo-udeps/issues/70), open), and it is
strictly better for this design: stable toolchain, structured JSON, and per-unit
attribution that answers the misplacement question directly instead of by differencing
two whole runs.

#### The lint is a tool input, not a repository setting

Cargo's `[lints]` table can carry the level, and it is tempting to put it in the
workspace lint catalog so every build emits the evidence for free. That is a trap.

The raw lint fires per compilation unit, and a *correct* workspace produces warnings.
Measured on one where every dependency is genuinely used — `lib1` by the library, `dev`
by an integration test — a plain `cargo check --all-targets` says:

```
warning: extern crate `dev`  is unused in crate `main`   (lib test unit)
warning: extern crate `lib1` is unused in crate `it`
warning: extern crate `main` is unused in crate `it`
```

Three warnings, nothing wrong. Each is true of its unit and meaningless in isolation:
dev-dependencies are in scope for the lib's test unit, an integration test does not use
what the library uses, and a test need not mention the crate it tests. Aggregating is
what turns these into an answer, and aggregation is precisely what a compiler warning
cannot do. This is [rust#95513](https://github.com/rust-lang/rust/issues/95513), still
open.

In this repository it would be worse than noisy. Clippy runs with `-D warnings`, so the
same fixture fails outright:

```
error: extern crate `dev` is unused in crate `main`
error: could not compile `main` (lib test) due to 1 previous error
```

So the lint level belongs to *this tool's own invocation* and nowhere else. The tool
installs a chaining `RUSTC_WORKSPACE_WRAPPER` and appends `--force-warn
unused_crate_dependencies` after Cargo has resolved configured and environment flags.
`--force-warn` cannot be lowered by crate attributes. Cargo's outer wrapper remains
outside this one, and an environment-selected workspace wrapper is invoked behind it.
The workspace wrapper must invoke the supplied compiler with the supplied arguments
unchanged. A driver that compiles in-process, such as `clippy-driver`, cannot be
attested through this chain. Unset the workspace wrapper for this check.
If Cargo requests `unused-externs` or `unused-externs-silent` JSON output, the wrapper
removes those options. The wrapper handles both `--json=...` and `--json ...`.
Rustc otherwise emits separate unused-extern records instead of
the lint diagnostics that this tool reads. The wrapper preserves the other JSON options
and compiler arguments.
The tool reads the stable Cargo configuration hierarchy for the caller's working
directory and refuses to replace a file-configured workspace wrapper whose executable
cannot be chained safely. Each analysis gets a fresh temporary directory under
Cargo's configured target directory, with separate `--target-dir` subdirectories
for plain checks, all-targets checks, and each package's doctests. For each of
these roots, the checker also sets Cargo's `build.build-dir` to its `build`
subdirectory, overriding both file configuration and `CARGO_BUILD_BUILD_DIR`.
Collection unit graphs use the same directories as compilation; independent
reconciliation queries do not collect compiler evidence. Cargo does not replay
lint diagnostics for cached artifacts, so isolating intermediates as well as
final artifacts keeps stale evidence from crossing phases or invocations and
leaves ordinary builds silent.

On Windows, the checker removes a verbatim (`\\?\`) prefix from `--manifest-path`
and the finished target and build directory paths only where it can preserve their
meaning. This keeps Cargo metadata and build messages consistent for evidence
matching and avoids passing needless prefixes to native build tools. Filesystem
identity, symlink and write checks, and private capture paths are unchanged.
Paths that require verbatim spelling keep it; downstream tools may still reject
those paths. Other platforms are unchanged.

Cargo's own lint, below, is exempt from this: it aggregates before reporting, so it can
sit in a manifest without lying about correct code.

Measured coverage, same fixture style:

| Case | Lint |
|------|------|
| Unused normal dependency | flagged, attributed to the lib unit |
| Unused dev-dependency | flagged under `--all-targets`, attributed to the test unit |
| Unused build-dependency | flagged, attributed to the `custom-build` unit |
| Proc-macro dependency used only through a `#[derive]` | silent — correctly treated as used |
| Dependency used only from a doctest | silent as invoked — rustdoc discards the compiler's stderr on success; recoverable with a `--test-builder` shim (see below) |

The last row is the only one needing extra machinery. Everything else that made udeps' output
awkward — the nightly, the filename matching, the two passes, build scripts and proc
macros — it handles.

What it does **not** change is the *envelope*: like udeps, it only knows about units
that were compiled, on one platform, with one feature selection. That envelope is
where §3's reclassification does the work — outside it, the answer is a manifest
defect rather than missing evidence.

One class needs an allow-list under either mechanism: a dependency linked for its side
effects and never named in source — an allocator, a `-sys` shim, a registrar run by a
constructor. rustc did not load it because nothing referenced it, so "unused" is
literally true and operationally wrong.

#### Availability and suppression

The lint landed in [rust-lang/rust#72342](https://github.com/rust-lang/rust/pull/72342)
("Warn about unused crate deps", merged 2020-05-27) and has been in the stable
allowed-by-default listing since **1.48.0** — absent in 1.47, present in 1.48, which
shipped in November 2020. It is old, not new. Verified firing on stable 1.93.1.

Which raises the obvious question: if rustc has answered this since 2020, why does
anyone run udeps or machete? Four reasons, and this tool has to supply all four or it
is no better:

1. **Nothing aggregates.** The lint reports per compilation unit, so a dependency used
   by the lib but not the integration test warns anyway. Read naively it looks broken,
   which is filed upstream as false positives
   ([#95513](https://github.com/rust-lang/rust/issues/95513), open). Aggregating
   "used" across units is the whole fix, and neither rustc nor cargo does it.
2. **There is no command.** `cargo check` warns; nothing turns those warnings into a
   verdict, an exit code, or a fix. The cargo-side integration that would make it
   turnkey is still unstable ([#98400](https://github.com/rust-lang/rust/issues/98400)).
3. **Doctests are missing**, as above.
4. **It needs a build.** machete answers in seconds on code that does not even compile;
   that cost profile is why it survives its own inaccuracy.

None of that argues for a second tool. It argues for one that enables the lint,
aggregates it, adds the questions the lint cannot answer, and reports.

rustc offers no per-dependency allow attribute. Measured:

| Suppression attempt | Effect |
|---------------------|--------|
| `#![allow(unused_crate_dependencies)]` at crate root | silences the lint for the **whole crate** |
| `#[allow(unused_crate_dependencies)]` on an item | no effect — the lint fires at crate level |
| `use dep as _;` in the crate root | silences it for **that one dependency** |
| `--extern nounused:dep=…` | rustc-side per-dependency switch, still unstable ([#98400](https://github.com/rust-lang/rust/issues/98400)) |

So the two things rustc offers are a blanket off-switch and a source edit. Neither is
acceptable as this tool's allow-list: a blanket allow disables the check exactly where
someone already knows a dependency is odd, and `use dep as _;` writes a lint workaround
into the user's crate root. The allow-list therefore stays in the manifest and is
applied by **filtering the lint's JSON output**, which also keeps one dialect for all
of the tool's checks.

Two upstream issues corroborate the design rather than threaten it.
[#95513](https://github.com/rust-lang/rust/issues/95513) (open) reports the lint's
"false positives" in packages with several targets — which is the per-unit output
described above, read without aggregating; aggregating across units is precisely the
fix. [#78346](https://github.com/rust-lang/rust/issues/78346) reported the doctest gap
and was closed by moving reporting from rustc to cargo, which does not change what is
observable through an ordinary invocation.

### `cargo`'s own `unused_dependencies` lint — the turnkey path

Cargo has since grown the missing half itself: a native `unused_dependencies` lint
that consumes rustc's per-unit information, aggregates it, and reports against the
manifest. It is enabled through `[lints.cargo]` and gated on `-Z cargo-lints`, so it
is nightly-only today:

```toml
[workspace.lints.cargo]
unused_dependencies = "warn"
```

```
warning: unused dependency
 --> main/Cargo.toml:8:1
help: remove the dependency
help: to still use for development builds, move to `dev-dependencies`
```

Measured against the same fixtures (`cargo +nightly check --all-targets -Z cargo-lints`):

| Case | Cargo's lint |
|------|--------------|
| Unused normal dependency | flagged, at its manifest line, with a fix suggestion |
| Normal dependency used only from `tests/` | flagged, **suggesting the move to `dev-dependencies`** — question 3, answered natively |
| Dependency used by the lib, or only by a test | correctly silent: it aggregates across units |
| Doctest-only dev-dependency | silent — no false positive |
| **Dev-dependency used by nothing at all** | **also silent** — dev-dependencies are not analyzed |

The last two rows go together: cargo avoids the doctest false positive by not looking
at dev-dependencies at all. That is the right conservative default for a compiler
warning and a real gap for a gate, because unused dev-dependencies are exactly what
this repository's second udeps pass exists to catch.

So the honest position is: cargo is going where this design is going, and will
eventually own the middle layer. Until `-Z cargo-lints` stabilizes and grows
dev-dependency coverage, this tool takes evidence from the rustc lint and aggregates it
itself — which works on stable and does cover dev-dependencies. When cargo's lint
covers them, this layer should shrink to consuming cargo's diagnostics instead, and the
tool keeps only the questions cargo does not answer: the workspace catalog, doctests,
optional/feature declarations, and over-broad declarations.

### Manifest evidence — what the TOML already says

The catalog check compares `[workspace.dependencies]` with the keys inherited
by every member (`workspace = true`). A workspace may also list its own packages
centrally, including their versions, before any member inherits them. An entry
with an explicit `path` relative to the workspace root or an absolute path
that resolves to a member package directory is therefore kept, even under
`--fix`. As Cargo does, the checker cancels `directory/..` in a dependency
path before following symlinks. When `--manifest-path` links to another
workspace's `Cargo.toml`, both member enumeration and relative catalog paths
use that target workspace.
The dependency key can be an alias. A matching name alone does not
exempt a registry entry, and a path to a nonmember does not qualify.

Feature definitions also carry manifest-level use. A dependency referenced through
`dep:name`, `name/feature`, or `name?/feature` is required even when crate source never
names it. A bare feature member names an implicit optional-dependency feature only when
no explicit feature shadows that name. These declarations are excluded from source
findings before compiler evidence is judged.

Rustc identifies an extern name, not the manifest declaration that introduced it. Normal
and development declarations share one runtime extern in development units, so the tool
suppresses source findings when that extern appears more than once across their target or
dependency tables. Build declarations belong to a separate build-script target and remain
independently attributable: a key repeated once at runtime and once for the build script is
still judged in both domains. The catalog check remains unaffected.

### Also evaluated, and not used

**`cargo machete`** walks every `.rs` file and regex-matches each dependency's name.
No compilation, so it reads code the compiler never built — but a dependency reached
only through a macro expansion never appears as text and looks unused, and it records
no notion of *where* a name occurred, so it cannot distinguish a library use from a
test one. Nothing in this design uses it.

**`cargo shear`** replaces that regex with rust-analyzer's parser, which is precise
about location but shares the blind spot: on this repository it called eight
macro-argument uses unused. Parsing is a better static analysis, not a different kind
of evidence.

**`cargo-unused-workspace-deps`** on crates.io answers the catalog question only, in a
single release from 2025 with no commits since — not something to pin.

## 3. The evidence model

There is exactly one source of truth about source-level use: **what the compiler
loaded**. Package-level checks require a nightly toolchain and gather that evidence
for every unit, doctests included. They do not have a weaker stable fallback. The
selector-free workspace catalog check remains manifest-only and runs on stable.

- **Positive evidence is authoritative.** If rustc loaded the crate while compiling
  any unit, the dependency is used.
- **Negative evidence is authoritative only within the build's envelope.** "No unit
  loaded it" is decisive for the platform, feature selection and target kinds that
  were built — and outside that envelope, as §1 argued, the answer is not "missing
  evidence" but "the declaration is too broad".

That second point is what makes a single source sufficient. A dependency reachable
only under `#[cfg(target_os = "macos")]` and declared unconditionally is *reported*,
because Cargo can express the condition and the manifest should say so:

```toml
[target.'cfg(target_os = "macos")'.dependencies]
core-foundation = { workspace = true }
```

The same applies to every neighbouring case, all of which Cargo can express:

| Where the only uses live | Declaration it should have |
|--------------------------|----------------------------|
| `#[cfg(target_os = …)]`, `#[cfg(windows)]`, `#[cfg(target_arch = …)]` | `[target.'cfg(…)'.dependencies]` |
| `#[cfg(feature = "x")]` | `optional = true`, enabled by feature `x` |
| `#[cfg(test)]`, `tests/`, `benches/`, `examples/` | `[dev-dependencies]` |
| `#[cfg(loom)]`, `#[cfg(fuzzing)]`, other custom cfgs | `[target.'cfg(loom)'.dependencies]` — Cargo evaluates target cfg with `RUSTFLAGS` applied, which is how this repository's `loom` check already declares its dependency |

The report says which of these to reach for. It does not attempt to detect *which* cfg
gates the code — that would mean parsing sources to guess at an author's intent, and
the author is better placed to pick the right expression than a lint is.

One class needs the allow-list: a dependency linked for its side effects and never
named — an allocator, a `-sys` shim, a registrar run by a constructor. rustc did not
load it because nothing referenced it, so "unused" is literally true and operationally
wrong.

### Doctests: invisible to the obvious routes, reachable by one

A doctest is compiled against the crate's dev-dependencies, so a dependency used only
from a `///` example is already declared in the right section — there is no
`[doctest-dependencies]` to move it to and nothing for the author to fix. But
`--all-targets` does not build doctests, so udeps reports it unused
([cargo-udeps#52](https://github.com/est31/cargo-udeps/issues/52), open), and cargo's
own lint sidesteps the problem only by ignoring dev-dependencies entirely.

Every direct route to the evidence is closed, measured on `nightly-2026-05-30`:

| Attempt | Result |
|---------|--------|
| `cargo udeps --doc` | No such flag; `--all-targets` is cargo's and excludes doctests |
| `cargo test --doc --no-run` | `error: Can't skip running doc tests with --no-run`, on stable *and* under `-Z unstable-options` |
| Plain `cargo test --doc`, then read the dep-info | Nothing to read: the doctest run emits no `.d` of its own |
| `RUSTDOCFLAGS=--emit=dep-info` | `error: the --test flag and the --emit flag are not supported together` |
| `rustdoc --emit=dep-info -Z binary-dep-depinfo` in *doc* mode | Emits udeps-shaped dep-info, but documents the crate rather than compiling doctests, so a doctest-only dependency is absent |
| Reading the `--extern` list cargo passes rustdoc | Cargo passes *every* dev-dependency whether the doctest uses it or not |
| `RUSTDOCFLAGS=-W unused_crate_dependencies` | Silent: rustdoc captures the compiler's stderr and discards it when compilation succeeds |

That last row is the tell. The lint is not absent — its output is *swallowed*. rustdoc
lets the compiler behind doctests be replaced (`--test-builder`, `-Z
unstable-options`), and a replacement is free to keep what rustdoc throws away:

The tool installs itself as a chaining `RUSTDOC` executable. After Cargo resolves
configured and environment rustdoc flags, the wrapper appends `-Z unstable-options
--no-run --test-builder <shim>`. The shim runs the real rustc with `--force-warn
unused_crate_dependencies`, replaces only diagnostic-format/color arguments with
`--error-format=human --color=never`, preserves those diagnostics for rustdoc, and
writes the unused-crate names it parses to one unique record per compiler invocation.
Measured, on a crate whose
`doconly` dev-dependency is used only from a doctest and whose `deaddev` is used
nowhere:

```
extern crate `deaddev` is unused in crate `rust_out`
extern crate `main`    is unused in crate `rust_out`
```

`doconly` is correctly absent — real compile evidence for a doctest. Three details
matter for the implementation:

- Every doctest compiles as a crate called `rust_out`, so diagnostics carry no
  per-doctest identity. None is needed: the question is "did *any* doctest use this
  dependency", so the shim's per-process records are unioned after rustdoc exits.
- The crate under test is itself passed as an `--extern` and is reported unused by any
  doctest that does not mention it. It is excluded from the analysis, not counted.
- The shim is this tool in another mode, the way `RUSTC_WRAPPER` tools work — not a
  shell script the user has to install.

`--test-builder` and `--no-run` are both `-Z unstable-options`, so this route is
nightly-only, and the tool requires nightly because of it. That is a deliberate trade:
the alternative is a second, text-based analysis for stable toolchains, which would
double the implementation to answer one question less reliably.

That leaves the honest summary of the composition:

- Compile evidence proves **use**; it never proves absence, because it only ever
  looked at one platform, one feature selection, and the target kinds it built.
- There is no second opinion. Source text is never consulted, so nothing can excuse a
  dependency the compiler did not load; outside the build's envelope the answer is a
  manifest defect, per section 3.
- Manifest evidence decides the questions that never reach source at all.

## 4. Questions answered

The tool answers five questions over one model of the workspace. The catalog question
is manifest-only; the rest need compile evidence.

| # | Question | Evidence | Covered today by |
|---|----------|----------|------------------|
| 1 | Is a `[workspace.dependencies]` entry inherited by any member? | manifest | nothing |
| 2 | Is a declared dependency used by its crate at all? | compile | udeps |
| 3 | Is a `[dependencies]` entry used only by tests, benches or examples? | compile (unit kind) | udeps' two-pass trick |
| 4 | Is a `[dev-dependencies]` entry unused, doctests included? | compile (`--all-targets` + doctest shim) | udeps' second pass, minus doctests |
| 5 | Is a dependency declared more broadly than the build ever uses it? | compile (absence) | nothing |

For question 3, the audit plans the default-target and all-target passes
separately. It binds successful compiler attestations to planned Cargo jobs and
uses the extern slots of those jobs to distinguish ordinary use from development
use. When a finding could change based on doctest use, the audit collects
compile-only doctest evidence for the eligible library and judges the resulting
observations.

Question 5 is question 2's finding phrased usefully: rather than "unused", the report
names the declarations Cargo offers — a target table, an optional dependency, a
dev-dependency — and lets the author pick. It does not guess which `cfg` gates the
code, and it is not a separate check.

## 5. How a run works

The questions divide cleanly in two, and that division is what makes impact scoping
safe:

- **Per-crate questions** — is this crate's dependency used, misplaced, or a dead
  dev-dependency? A crate's dependencies can only be used by that crate's own code, so
  each verdict needs that crate's compile evidence and nothing else.
- **One workspace-global question** — is a catalog entry inherited by anybody? That
  needs every member's manifest and no compile evidence at all, because inheritance is
  written in TOML.

So the expensive half scopes to whatever packages the caller selected, and the cheap
half always reads the whole workspace.

One invocation has four phases, with no alternate static-analysis path.

**1. Read the workspace.** `cargo metadata --no-deps` for the member set and each
member's declared dependencies by section; the root manifest for the catalog and
the allow-lists. This phase alone answers question 1, and it always reads *every*
member regardless of package selection — see below.

**2. Gather compile evidence.** Twice — once over default targets, once over
`--all-targets` — into separate target directories. Cargo emits fresh
`compiler-artifact` messages for cached units without replaying their lint diagnostics;
sharing artifacts would therefore make the unit count exceed the report count and turn
an unused dependency into false evidence of use. The two runs answer different
questions; see phase 4.

The tool runs `cargo +nightly check <selection> --all-targets --all-features
--target-dir target/unused-deps/run-<unique>/all-targets --message-format=json`
with its chaining rustc wrapper; the default-target pass uses the sibling `plain`
directory. The whole run directory is new for every invocation.
Explicit package selectors are first resolved and deduplicated against the
workspace metadata. A selector that matches no workspace member fails before
`cargo check` or `cargo test --doc` starts. Only distinct workspace members are
forwarded, each as an exact workspace-only name pattern: `fixture` becomes `[f]ixture`.
The one-character class preserves the exact name while forcing Cargo's package
pattern selection. That selection is workspace-scoped by name and cannot select
a registry package; any requested version was already checked against workspace
metadata. Workspace-only pattern matching is current
[Cargo implementation behavior](https://github.com/rust-lang/cargo/blob/df742db36461027c257890d835485e9b7e55d83b/src/ops/cargo_compile/packages.rs#L81-L93),
not an explicitly documented part of the `--package` glob contract. The
`cargo_package_globs_keep_evidence_on_the_workspace_member` integration test
pins the behavior through both compile and doctest evidence so a future Cargo
change is detected when the tested toolchain advances.

This form is intentionally used for every explicit member rather than switching
between bare names, URL package IDs, and a special non-ASCII fallback. It uses
the same mechanism for ASCII and non-ASCII names, avoids Cargo's
percent-encoding problem for URL package IDs, and keeps nested command lines
short when many members are selected. The absolute-path portion of a
source-qualified ID would otherwise be repeated for every `--package` argument
and could exceed the Windows process command-line limit. `--workspace` and
`--exclude` retain their Cargo forms.
The wrapper preserves Cargo's resolved flags and appends the non-overridable lint for
this run only, never in the workspace lint catalog. Every diagnostic carries the target
it came from, so the output is a stream of `(target, target kind, extern name, unused)`
facts.

**3. Gather doctest evidence.**

The tool runs `cargo +nightly test --doc --package <package-spec> --all-features`
with itself as a chaining rustdoc executable. The capture directory uses the
filesystem-safe package name rather than the Cargo pattern. That wrapper
appends the unstable test-builder options
without replacing Cargo's active rustdoc flags, and chains to `RUSTDOC` when set or
otherwise to the rustdoc in the active rustc's sysroot, so no rustup is required.
`<self>` then acts as the test-builder:
it invokes the real rustc with `--force-warn unused_crate_dependencies`, writes one
unique capture record, and forwards rustc's diagnostics and exit status. Per-process
records avoid concurrent append interleaving.
If `cargo test --doc` exits unsuccessfully, the error names the package rather
than its Cargo pattern and includes Cargo's stderr.

**4. Aggregate and judge.** The diagnostics are per *unit*, and cargo compiles a
library or binary twice under `--all-targets` — plainly and with `cfg(test)` — while
saying nothing in the message about which of the two spoke. Attribution is therefore by
counting, **per target**:

- Identify a target by its package manifest, exact Cargo target kind, name,
  and source path. The path distinguishes a same-named library and binary
  even when Cargo reports both as `bin` because the library sets
  `crate-type = ["bin"]`.
- Count the units cargo compiled for each target, from its artifact messages.
- Count how many of them reported each dependency unused.
- A target *used* a dependency when fewer of its units reported it than had it in
  scope. The all-targets count does not tell us whether the plain unit or the
  `cfg(test)` unit used it.

The rule is the same for every target, because "compiled twice" is not a property of
libraries. A test, bench or example declared `test = true` is also built plainly and
under `cfg(test)`, and reading a single report there as "unused" would convict a
dependency the target's own `cfg(test)` code uses. The one distinction that does matter
is scope: a dev-dependency is in scope only for the `cfg(test)` unit of a library or
binary, so there a lone report is that unit's and means unused.

A third number estimates the units of `T` that had `D` in scope: `scope(T, D)`.
The tool uses `units(T)` except for a dev-dependency of a library or binary,
where only the `cfg(test)` unit has it in scope and the count is 1.

Two questions follow, and they are not the same question — nor answerable from the same
run.

**Did any unit use `D`?** — `reports(T, D) < scope(T, D)`. A unit reports
exactly when `D` was in scope and went unused, so fewer reports than
in-scope units means some in-scope unit used it. This inference requires an accurate
scope count. The all-targets pass still counts units where an optional normal
dependency is disabled; their silence can make a wholly unused optional dependency
appear **misplaced** rather than **unused**.

**Did any *plain* unit use `D`?** — For a normal dependency that is unconditional
and not optional, `units(T) > 0` and `reports(T, D) < units(T)`, read from a **second run
that builds default targets only**. Cargo may compile the same code target with
separate feature sets, for example as a workspace member and as a build dependency.
If either unit loads the extern, it belongs in `[dependencies]`. For optional and
target-qualified declarations, a silent unit may not have received the extern, so
the plain rule still requires an artifact and zero reports for the target.

That second run is not a convenience. In an `--all-targets` run the plain and
`cfg(test)` units are indistinguishable, and the tempting inference — if one of a plain
and a test unit reports, it must be the plain one, because `cfg(test)` compiles a
superset — is **false**.
`#[cfg(not(test))]` code is excluded from the test unit, so a dependency used only there
is used by the library and reported by the `cfg(test)` unit. Inferring would move a
production dependency into `[dev-dependencies]`. The tool runs the extra pass instead,
and a regression test pins the case.

Production use is the second question, asked of every code target. Use anywhere is the
first, asked of code targets and of test, bench and example targets alike — those are
compiled twice as well when declared `test = true`, so the shape of the rule cannot
depend on the kind of target. A dependency is used if any target says so: the union,
never a pool.

Measured on a package with a library, one binary and one integration test:

| target | units | `libonly` | `binonly` | `devdep` |
|--------|-------|-----------|-----------|----------|
| `lib/main` | 2 | 0 | 2 | 1 |
| `bin/one` | 2 | 2 | 0 | 1 |
| `test/it` | 1 | 1 | 1 | 0 |

`libonly` is used by the library — zero reports there — though the binary reports it
twice. `binonly` is the mirror image. `devdep` reports once against each code target:
that is the `cfg(test)` unit, the only one it was ever in scope for, so those count as
unused. Zero reports against the test target is what spares it. Pooling any row or any
column would convict something.

Doctest evidence joins here, gathered per package because rustdoc feeds each snippet to
the test builder on stdin and the shim cannot tell which crate it came from. Cargo can,
so the doctest pass runs one package at a time. Packages without a library target are
skipped: asking cargo for their doctests is an error, not an empty answer.

Allow-listed names are dropped before judging, as is the crate under test, which
rustdoc passes to every doctest as an `--extern`.

Reading the counters gives every verdict directly:

| Declared in | Used by lib/bin | Used by test/bench/example/doctest | Verdict |
|-------------|-----------------|-----------------------------------|---------|
| `[dependencies]` | yes | — | fine |
| `[dependencies]` | no | yes | **misplaced** — move to `[dev-dependencies]` |
| `[dependencies]` | no | no | **unused** |
| `[dev-dependencies]` | — | yes | fine |
| `[dev-dependencies]` | — | no | **unused dev-dependency** |

Catalog entries are judged in phase 1 using manifest evidence and Cargo's
workspace membership, without compiling packages.

The two halves interact in one direction. A member that inherits a catalog entry it does
not use is a per-crate finding; the catalog entry stays "inherited" and therefore clean
until that member's declaration is removed. A later run may report the
catalog entry unless it points to a member or is explicitly allowed.

## 6. User-visible shape

### Invocation

```text
cargo +nightly unused-deps [--manifest-path <PATH>]
    [-p <SPEC>...] [--package-file <PATH>...]
    [--workspace [--exclude <SPEC>...]]
    [--check <NAME>...] [--fix] [--require-workspace]
```

| Option                | Default      | Meaning                                                                      |
|-----------------------|--------------|------------------------------------------------------------------------------|
| `--manifest-path`     | `Cargo.toml` | Workspace root or crate manifest to check.                                   |
| `-p`, `--package`     | *(none)*     | Gather compile evidence for an exact package name or `name@version`. Repeatable. |
| `--package-file`      | *(none)*     | Read exact package specs from a UTF-8 file, one per line. Repeatable; combined with `--package` and other files. |
| `--workspace`         | *(off)*      | Gather compile evidence for every workspace member.                          |
| `--exclude`           | *(none)*     | Exclude an exact package name or `name@version` from `--workspace`. Missing exclusions retain Cargo's warning-only behavior. |
| `--check`             | *(all)*      | Restrict per-package checks to `unused` and/or `misplaced`; catalog still runs. |
| `--fix`               | *(off)*      | Remove unused catalog entries; retain workspace-member path entries.         |
| `--require-workspace` | *(off)*      | Treat a manifest with no `[workspace]` table as an error.                    |

The catalog check always reads every workspace member and always runs, including
when no package selector is supplied. Package selection applies only to compile
evidence. This gives impact-scoped callers a safe zero-selection representation:
invoke the tool with no selector to check the global catalog without compiling any
package. An ordinary full-workspace run is explicit as `--workspace`.

Package files accept LF or CRLF line endings and one optional leading UTF-8 BOM.
Empty lines are ignored alongside package specs, but nonempty whitespace-only
files are rejected. Nonempty lines must be exact package names or
`name@version`, without whitespace, comments, glob patterns, or command-line
tokens. Missing or unreadable files, invalid UTF-8, malformed lines, and specs
that do not resolve to exactly one workspace member fail explicitly before any
check or fix. Malformed-line errors identify the file and line number.
Relative file paths are resolved from the caller's working directory, independently
of `--manifest-path`. As with `--package`, `--package-file` conflicts with
`--workspace`.

An empty package file adds no selectors, so supplying only empty files runs the
global catalog check without loading compiler evidence. It does not skip the
catalog check or prevent `--fix` from removing uninherited entries.

Package-level checks require nightly because collecting doctest evidence uses
rustdoc's unstable `--no-run` and `--test-builder` options. A selector-free
catalog-only invocation is manifest-only and runs on stable.

### Manifests without a `[workspace]` table

A manifest with no `[workspace]` table has no catalog, so there is nothing this
check can be wrong about. It reports that on stderr and succeeds.

That default exists because the check is invoked from cargo-anvil, which manages
single-crate repositories as well as workspaces. A generated recipe runs the same
command everywhere, so a hard error here would make the check unusable in exactly
the repositories that never had the problem, and each of them would need a local
opt-out. Succeeding is also the honest answer: the property "no catalog entry goes
uninherited" holds vacuously.

`--require-workspace` restores the strict reading for callers that know they are
pointing at a root manifest and want a misdirected `--manifest-path` to fail rather
than pass quietly.

### Allowed entries

A deliberate exception is declared in the workspace manifest, not on the command
line, because the generated CI recipe invokes the tool with a fixed argument list:

```toml
[workspace.metadata.unused-deps]
allowed = ["kept-on-purpose"]

[package.metadata.unused-deps]
allowed = ["package-local-side-effect"]
```

A workspace-level allowed name suppresses both catalog and source-level findings. A
package-level name suppresses source findings for that package, including in a standalone
non-workspace crate. A workspace-level entry is stale only when neither the workspace
catalog nor any member manifest declares that name. This lets an inherited or direct
side-effect dependency use the same suppression without the catalog phase incorrectly
recommending that the exception be removed. A stale entry produces a warning without
changing the exit code.

### Reporting

Catalog findings are written to stderr in manifest order. Package findings name the
package, exact dependency table (including any target predicate), dependency, verdict,
remediation, and manifest path. Compiler or doctest collection failures are errors, not
ordinary findings. Success summaries go to stdout.

### Exit codes

| Code | Meaning |
|------|---------|
| 0    | No catalog or selected package findings — or, under `--fix`, catalog findings were removed successfully. |
| 1    | An unused catalog entry, selected unused/misplaced declaration, invalid selector/configuration, manifest/workspace error, or compiler/doctest evidence failure. |

A `[workspace]` table with no `dependencies` catalog is a pass: no entry can be
uninherited when none is declared. Configured allow-list names are still compared with
member declarations, and only names declared nowhere are reported as stale. A manifest
with no `[workspace]` table at all is a pass with a note on stderr, or an error under
`--require-workspace`.

The exit code is returned from `run` as an `ExitCode` rather than raised with
`std::process::exit`, so `main` unwinds normally. That matters under coverage
instrumentation, where an abrupt exit can skip the profile flush on some platforms.

### `--fix`

The manifest is rewritten with `toml_edit`, so formatting, ordering, and comments on
surviving entries are preserved. Comment handling follows the manifest's own reading
order:

- Comments attached to a removed entry are carried forward to the next surviving
  entry, so a group header such as `# --- external dependencies ---` keeps labeling
  the group it introduces.
- When the removed entries are the last in the table, the carried comments are
  appended after the final surviving entry's *value*, keeping them at the end of the
  table where they were written. Attaching them to that entry's key prefix would
  hoist them above it and relabel a surviving dependency.
- When every entry is removed, the carried comments go with them. A header for a
  group that no longer exists is not worth preserving.

Only comment-bearing decor is carried; blank-line padding from a removed entry is
dropped.

`Cargo.lock` is unaffected by construction: an entry no member inherits never
contributed a node to the dependency graph. The tool never touches the lockfile, and
a lockfile that changes after a fix indicates unrelated drift.

The workspace root manifest is the one file whose loss breaks every other tool in
the repository, so it is never truncated in place. The replacement is written to a
temporary file in the manifest's own directory and renamed over the original, which
is atomic on a single filesystem. Before that rename Cargo re-resolves the member
set and compares it with the original set. The tool resolves catalog paths
again, including previously missing paths: if a planned removal now points
to a member, it leaves the whole catalog unchanged. The root manifest and every
original member manifest are re-read and compared against the bytes used by
detection. `cargo metadata` and member scanning run in between, which is a wide
enough window for an editor to save into an input or for a glob to match a new
member. A change that lands there aborts the fix rather than letting the command
remove a catalog entry from evidence that is no longer current. These comparisons
narrow the remaining window rather than closing it; a change landing after them
can still be overwritten or invalidated by the catalog change.

Replacing a file by rename brings the temporary file's identity with it, so two
properties an in-place write would have kept are restored deliberately. The manifest's
permissions are read first and applied to the replacement, because a temporary file is
created owner-only and a rename carries its mode rather than inheriting the target's —
otherwise a world-readable manifest silently comes back owner-only, which git does not
track. A symlinked manifest is resolved first, so the rename lands on the file the link
points at instead of replacing the link with a regular file.

#### Carried comments can be misattributed

A group header and a note about one specific dependency are the same thing to the
parser — comment lines in an entry's decor. Where that decor lives depends on how the
entry is written: on the key for a plain value, on the table for a
`[workspace.dependencies.name]` sub-table, and on the first inner key for a dotted
`name.version = "1"`. Comments are read from, and written to, the same slot; reading
one slot and writing another would render both and put text in the manifest that
nobody wrote.

When the noted entry is the one removed, its note lands on the next surviving entry
and reads as if it were written about that one, which is worse than dropping it: a
dropped comment shows up in the `--fix` diff, a wrong attribution outlives it.

The carry-forward still earns its keep for headers, so it stays, and the relocation is
made visible instead: every move is reported on stderr, naming the entries the
comments came from and the entry they landed on, so whoever reviews the diff knows
which lines to check.

Comments cannot always be placed. When the removed entries are last in the table the
carried text has to go *after* the final survivor rather than ahead of it, and only a
plain value has a suffix to append to — so a dotted key or a sub-table survivor there,
and an emptied table with no survivor at all, lose the comments with the group they
introduced. That is reported as a drop. (A dotted survivor elsewhere in the table is
carried onto normally; it is only appending *after* one that has nowhere to go.) The
report describes what happened rather than what was attempted: claiming a move that
did not happen would send the reviewer hunting for text that is not in the diff.

## 7. CI integration

The complete check is intended to replace both `cargo-udeps` and `cargo-machete`.
Anvil runs both `cargo-unused-deps` and `cargo-udeps` in `pr-fast`.

Generated setup installs the pinned 0.3.0 release from crates.io rather than
relying on an unpublished local build.

The Anvil recipe always examines workspace dependencies, even when there are no
required packages. After `anvil-impact` completes, it obtains the `required` tier
by passing the current invocation's `required.packages` file directly with
`--package-file`, without PowerShell. An empty file produces no package selectors,
so only the workspace inheritance check runs. A nonempty whitespace-only file is
malformed and fails rather than silently suppressing package analysis. With
impact disabled, the recipe passes `--workspace` and checks every workspace package.

Standalone, grouped, and CI invocations are check-only by default. Explicit local
`just anvil-unused-deps --fix` forwards the catalog-only fix option without
disabling the selected package checks.

This split is essential. A workspace-root manifest change may be invisible to
package-level impact analysis, so skipping the check when no packages are required
could miss an uninherited catalog entry. Conversely, compiling the whole workspace merely to ask
the global manifest question would discard the value of impact scoping.

## 8. Out of scope

- Unused entries in a nested workspace's catalog; each workspace root is checked by
  its own invocation.
- `[patch]`, `[replace]`, and `[profile]` tables.
- Dependencies used only on uncompiled platforms or feature selections. The allow-list
  handles intentional cases; exhaustively cross-compiling every target is not a lint.
- Automatically deleting a package dependency or moving a misplaced declaration.
  Compile evidence is sufficient to fail and explain, not to edit uncompiled paths.
