# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.10.0] - 2026-12-31

- ⚠️ Breaking

  - cargo-gamma: require workspace-relative `hints-output` without `..`. For external paths, remove the setting and use `--hints-output` or `hints --output`. `merge --json-report` rejects mixed shard counts even without weights. It also rejects incompatible effective weights. Start a new reporting window when either changes.

- ✨ Features

  - cargo-gamma: add layered hints, cleanup, and weighted shards ([#547](https://github.com/microsoft/ox-tools/pull/547))

- 🐛 Bug Fixes

  - cargo-gamma: distinguish suppressed explicit mutant IDs ([#515](https://github.com/microsoft/ox-tools/pull/515))

## [0.9.3] - 2026-12-17

- ✨ Features

  - gamma: add opt-in nightly libtest fail-fast ([#478](https://github.com/microsoft/ox-tools/pull/478))

- 🐛 Bug Fixes

  - cargo-gamma: honor NEXTEST_PROFILE in nextest test runs ([#505](https://github.com/microsoft/ox-tools/pull/505))

- ⚡ Performance

  - cargo-gamma: reduce repeated work in mutation test runs ([#476](https://github.com/microsoft/ox-tools/pull/476))

## [0.9.2] - 2026-12-14

- 🐛 Bug Fixes

  - cargo-gamma: clarify ungraded max-flaky diagnostics and gate docs
  - cargo-gamma: report over-budget flaky merge gates before ungraded score

- ✔️ Tasks

  - cargo-gamma: refresh v0.9.2 changelogs
  - cargo-gamma: regenerate v0.9.2 changelogs from v0.9.1 boundary
  - cargo-gamma: release v0.9.2

- 🧩 Miscellaneous

  - cargo-gamma: vacuously pass gates for all-unviable and all-ignored populations

## [0.9.1] - 2026-12-10

- ✨ Features

  - cargo-anvil: use cargo-spellotron 0.1.1 and cargo-gamma 0.9.0 ([#448](https://github.com/microsoft/ox-tools/pull/448))

- 🐛 Bug Fixes

  - cargo-gamma: continue after stale nextest test hints ([#450](https://github.com/microsoft/ox-tools/pull/450))

- ✔️ Tasks

  - set 100% coverage requirement, add missing tests and coverage exclusion ([#447](https://github.com/microsoft/ox-tools/pull/447))

## [0.9.0] - 2026-12-04

- 🐛 Bug Fixes

  - cargo-gamma: keep large mutation schemas compilable ([#430](https://github.com/microsoft/ox-tools/pull/430))

- ✔️ Tasks

  - update Anvil to cargo-gamma 0.8.0 ([#400](https://github.com/microsoft/ox-tools/pull/400))

## [0.8.0] - 2026-11-24

- 🐛 Bug Fixes

  - cargo-gamma: address audit findings ([#381](https://github.com/microsoft/ox-tools/pull/381))

## [0.7.1] - 2026-11-20

- 🐛 Bug Fixes

  - cargo-gamma: skip standalone Rust scripts in mutation diffs

## [0.7.0] - 2026-11-19

- 🐛 Bug Fixes

  - cargo-gamma: strengthen admission proofs and compiler isolation ([#367](https://github.com/microsoft/ox-tools/pull/367))

## [0.6.0] - 2026-11-06

- 🐛 Bug Fixes

  - cargo-gamma: replace previous reports when a run selects no mutants ([#345](https://github.com/microsoft/ox-tools/pull/345))

## [0.5.0] - 2026-11-04

- ✨ Features

  - cargo-gamma: promote hints after runs
  - cargo-gamma: release v0.5.0

- 📚 Documentation

  - cargo-gamma: regenerate command reference

- 🧩 Miscellaneous

  - Adopt cargo-gamma in Anvil and remediate campaign survivors ([#327](https://github.com/microsoft/ox-tools/pull/327))

## [0.4.0] - 2026-10-28

- ✨ Features

  - cargo-gamma: enforce memory ceilings on macOS by sampling ([#249](https://github.com/microsoft/ox-tools/pull/249))
  - cargo-gamma: filter mutants by regex ([#242](https://github.com/microsoft/ox-tools/pull/242))
  - cargo-gamma: add remainder and addition-assignment substitutions ([#245](https://github.com/microsoft/ox-tools/pull/245))
  - cargo-gamma: improve campaign reliability and mutation detection ([#282](https://github.com/microsoft/ox-tools/pull/282))

- 🐛 Bug Fixes

  - cargo-gamma: handle macOS process group cleanup and CLI builds ([#240](https://github.com/microsoft/ox-tools/pull/240))
  - cargo-gamma: mutate comparisons in match guards ([#246](https://github.com/microsoft/ox-tools/pull/246))
  - cargo-gamma: support binary-only package selections ([#241](https://github.com/microsoft/ox-tools/pull/241))

- 🧩 Miscellaneous

  - Kill a bunch of mutants ([#315](https://github.com/microsoft/ox-tools/pull/315))

## [0.3.0] - 2026-10-12

- ✨ Features

  - resume interrupted campaigns and streamline mutant testing ([#248](https://github.com/microsoft/ox-tools/pull/248))
  - improve campaign scheduling and UX ([#208](https://github.com/microsoft/ox-tools/pull/208))
  - optimize campaigns and harden mutation results ([#198](https://github.com/microsoft/ox-tools/pull/198))
  - optimize mutation campaigns ([#187](https://github.com/microsoft/ox-tools/pull/187))

- 🐛 Bug Fixes

  - address post-merge review feedback ([#236](https://github.com/microsoft/ox-tools/pull/236))
  - exclude test modules from coverage ([#229](https://github.com/microsoft/ox-tools/pull/229))

- 🧩 Miscellaneous

  - Release cargo-gamma 0.3.0 ([#227](https://github.com/microsoft/ox-tools/pull/227))
  - Address Sander's 'Tsunami of Feedback' ([#221](https://github.com/microsoft/ox-tools/pull/221))

## [0.2.1] - 2026-09-09

- ✨ Features

  - anvil: replace legacy CI with aggregate gate ([#158](https://github.com/microsoft/ox-tools/pull/158))

- 🐛 Bug Fixes

  - cargo-gamma: stabilize builds and baseline diagnostics ([#163](https://github.com/microsoft/ox-tools/pull/163))

## [0.2.0] - 2026-09-03

- 🐛 Bug Fixes

  - harden discovery and process cleanup
  - address hardening feedback ([#144](https://github.com/microsoft/ox-tools/pull/144))

## [0.1.0] - 2026-09-02

- Initial release.
