# Changelog

## [Unreleased]

## [0.10.0] - 2026-12-15

- 🐛 Bug Fixes

  - finalize Anvil mutation diffs with native cargo-each cleanup

## [0.9.0] - 2026-11-24

- ✨ Features

  - cargo-each: add cargo-specs and unified source-qualified inputs

- 🐛 Bug Fixes

  - cargo-gamma: strengthen admission proofs and compiler isolation ([#367](https://github.com/microsoft/ox-tools/pull/367))

## [0.8.0] - 2026-11-12

- ✨ Features

  - cargo-each: generalize JSON record execution ([#351](https://github.com/microsoft/ox-tools/pull/351))

- 🐛 Bug Fixes

  - stabilize scheduled checks and close Linux mutation coverage gaps ([#357](https://github.com/microsoft/ox-tools/pull/357))

- ✔️ Tasks

  - update dependencies, build tools, actions, and Rust ([#330](https://github.com/microsoft/ox-tools/pull/330))

- 🧩 Miscellaneous

  - Adopt cargo-gamma in Anvil and remediate campaign survivors ([#327](https://github.com/microsoft/ox-tools/pull/327))
  - Kill a bunch of mutants ([#315](https://github.com/microsoft/ox-tools/pull/315))

## [0.7.0] - 2026-10-27

- ⚠️ Breaking

  - replace `--target-required-feature <FEATURE>` with
    `--target-filter required-feature:<FEATURE>` as part of target filtering
    ([#259](https://github.com/microsoft/ox-tools/pull/259))

## [0.6.0] - 2026-10-20

- ✨ Features

  - expose source-qualified package identities

- 🐛 Bug Fixes

  - make identity regressions deterministic

- ✔️ Tasks

  - bump version to 0.6.0

## [0.5.0] - 2026-10-13

- ⚠️ Breaking

  - remove --exclude-filter; use --filter 'not ...'

- ✨ Features

  - resume interrupted campaigns and streamline mutant testing ([#248](https://github.com/microsoft/ox-tools/pull/248))
  - add doctest capability filter

- ✔️ Tasks

  - release v0.5.0

- ♻️ Code Refactoring

  - unify package filtering

- 🧩 Miscellaneous

  - Merge remote-tracking branch 'origin/main' into makolnek-microsoft-cargo-each-doctest-filter

## [0.4.0] - 2026-10-06

- ✨ Features

  - add optional workspace version and JSON records ([#216](https://github.com/microsoft/ox-tools/pull/216))

- 🐛 Bug Fixes

  - harden command scheduling and process-boundary failure handling ([#208](https://github.com/microsoft/ox-tools/pull/208))
  - simplify timeout cleanup ([#222](https://github.com/microsoft/ox-tools/pull/222))

- 🔧 Maintenance

  - make parallel output ordering tests deterministic and simplify internal failure plumbing ([#221](https://github.com/microsoft/ox-tools/pull/221))

## [0.3.0] - 2026-09-23

- ✨ Features

  - add portable execution inputs ([#176](https://github.com/microsoft/ox-tools/pull/176))

## [0.2.0] - 2026-09-11

- Initial release.
