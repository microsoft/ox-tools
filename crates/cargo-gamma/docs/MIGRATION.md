# Migrating to the next cargo-gamma release

## Contents

- [List commands](#list-commands)
- [Default mutator selection](#default-mutator-selection)
- [Survivor selection](#survivor-selection)
- [Suppression commands](#suppression-commands)
- [Estimate option](#estimate-option)
- [Test selection and uncovered verdicts](#test-selection-and-uncovered-verdicts)
- [Baseline-failure artifacts](#baseline-failure-artifacts)

The next cargo-gamma release is breaking. Upgrade every developer and CI
installation that shares configuration, hints, or artifacts before promoting
new hints.

## List commands

The former `list [WHAT]` value is now a subcommand.
Bare `cargo gamma list` still means `cargo gamma list mutants`.
Place options after the selected subcommand:

| Previous invocation | New invocation |
| --- | --- |
| `cargo gamma list [OPTIONS]` | `cargo gamma list mutants [OPTIONS]` |
| `cargo gamma list [OPTIONS] mutants` | `cargo gamma list mutants [OPTIONS]` |
| `cargo gamma list [OPTIONS] files` | `cargo gamma list files [OPTIONS]` |
| `cargo gamma list [OPTIONS] mutators` | `cargo gamma list mutators [OPTIONS]` |
| `cargo gamma list [OPTIONS] presets` | `cargo gamma list presets [OPTIONS]` |

Each subcommand accepts only its own options.
Use population and file selection options with `mutants` or `files`.
Use registry selection options with `mutators` or `presets`.

## Default mutator selection

Ordinary runs now skip uncertain zero decrements, uncertain expression
increments or decrements, and filter removals whose receiver is not known to be
an iterator. Mutations in clear signed, numeric, or iterator contexts remain
enabled, and `literal.int_increment` still changes `0` to `1`.

A non-default selector also includes uncertain locations for
`literal.int_decrement`, `expr.increment`, `expr.decrement`, and `iter.remove_filter`.
This selector can be the mutator name, its family, another preset containing it,
or `all`. For the broadest candidate population, name the relevant selector
instead of relying on the default population.

## Survivor selection

`--only-survivors` is now a flag that reads the current artifact directory. Scripts that supplied
a report path as its value must place that report at `<ARTIFACT_DIR>/gamma-report.json` and pass
`--artifact-dir <ARTIFACT_DIR> --only-survivors`.

## Suppression commands

`cargo gamma suppress` and `cargo gamma unsuppress` now preview their edits by
default. Add `--apply` to write the displayed changes. Existing scripts that
relied on the old write-by-default behavior must add that flag.

## Estimate option

`cargo gamma run --estimate` is no longer supported. It combined an initial
projection with live execution, but the projection did not account
for compiler withdrawal, learned hints, test-resource contention, or changing
selection costs. Use ordinary count-based progress or `--dashboard` while a
campaign runs.

## Test selection and uncovered verdicts

Runs use checked exact and inferred tests, then fall back to each complete
reachable test binary. There is no up-front reachability sampling phase.
Remove the obsolete `--optimize-test-execution` CLI flag and
`optimize-test-execution` TOML setting: optimization is now the default, and
strict configuration parsing rejects the removed setting.
A sealed observation is a complete record with a trusted end marker.
Gamma can use sealed, passing whole-binary observations from another
replacement at the same stable source site to establish `uncovered`.
This requires deterministic reachability: the same inputs reach the same sites.

`--whole-test-binaries` explicitly disables case-level selection, including
selection from checked hints, and deterministic reach narrowing. Use it when
tests have nondeterministic reachability and every selected case in a reachable
binary must run for each mutant.
This is a conservative opt-out of the new test-selection defaults, not a required replacement
for the removed optimization flag or setting.

Runs also use the `gamma-default` build profile, with optimization level 2,
unless you select a profile explicitly. The profile keeps debug assertions and
overflow checks. `--whole-test-binaries` does not change the build profile.
Use `cargo gamma run --profile test --whole-test-binaries` to restore both the
previous test profile and whole-binary selection.

## Baseline-failure artifacts

The `baseline-failures/` tree replaces the single `baseline-failure.json` artifact.
Each failed test now has a stable directory beneath
`baseline-failures/<package>/<target>/tests/<test-name>/` containing
`failure.json` and `diags.json`.
Unnamed binary failures use a directory named for the failure category.
Update artifact collectors and links that depend on the old filename.
