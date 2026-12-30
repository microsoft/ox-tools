# Changelog

## [Unreleased]

## [0.10.0] - 2026-12-30

- ⚠️ Breaking

  - cargo-gamma: require workspace-relative `hints-output` without `..`. For external paths, remove the setting and use `--hints-output` or `hints --output`.

- ✨ Features

  - cargo-gamma: add layered hints, cleanup, and weighted shards ([#547](https://github.com/microsoft/ox-tools/pull/547))

- 🐛 Bug Fixes

  - cargo-gamma: distinguish suppressed explicit mutant IDs ([#515](https://github.com/microsoft/ox-tools/pull/515))

## [0.9.3] - 2026-12-17

- ✨ Features

  - gamma: add opt-in nightly libtest fail-fast ([#478](https://github.com/microsoft/ox-tools/pull/478))

- 🐛 Bug Fixes

  - cargo-gamma: preserve cfg context in macro shadowing ([#510](https://github.com/microsoft/ox-tools/pull/510))
  - cargo-gamma: bound schemas and resolve deferred regressions ([#507](https://github.com/microsoft/ox-tools/pull/507))
  - cargo-gamma: honor NEXTEST_PROFILE in nextest test runs ([#505](https://github.com/microsoft/ox-tools/pull/505))

- ⚡ Performance

  - cargo-gamma: reduce repeated work in mutation test runs ([#476](https://github.com/microsoft/ox-tools/pull/476))

## [0.9.2] - 2026-12-14

- 🐛 Bug Fixes

  - cargo-gamma: clarify ungraded max-flaky diagnostics and gate docs
  - cargo-gamma: simplify union ungradeable guard and cover merge gate mutants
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
  - cargo-anvil: normalize remote hostnames in backend detection and bump to 0.33.5 ([#468](https://github.com/microsoft/ox-tools/pull/468))

- ✔️ Tasks

  - set 100% coverage requirement, add missing tests and coverage exclusion ([#447](https://github.com/microsoft/ox-tools/pull/447))

- ♻️ Code Refactoring

  - cargo-gamma: replace self-copied test executables with in-process coverage ([#433](https://github.com/microsoft/ox-tools/pull/433))

## [0.9.0] - 2026-12-04

- 🐛 Bug Fixes

  - cargo-gamma: keep large mutation schemas compilable ([#430](https://github.com/microsoft/ox-tools/pull/430))
  - cargo-gamma: isolate configuration tests and shorten test caches ([#405](https://github.com/microsoft/ox-tools/pull/405))

- ✔️ Tasks

  - update Anvil to cargo-gamma 0.8.0 ([#400](https://github.com/microsoft/ox-tools/pull/400))

- Feature

  - introduce cargo-spellotron, an all-Rust spell checker ([#415](https://github.com/microsoft/ox-tools/pull/415))

## [0.8.0] - 2026-11-24

- ✨ Features

  - cargo-anvil: add cargo-unused-deps check ([#378](https://github.com/microsoft/ox-tools/pull/378))

- 🐛 Bug Fixes

  - cargo-gamma: address audit findings ([#381](https://github.com/microsoft/ox-tools/pull/381))

## [0.7.1] - 2026-11-20

- 🐛 Bug Fixes

  - cargo-gamma: skip standalone Rust scripts in mutation diffs

- ♻️ Code Refactoring

  - cargo-aprz: migrate time handling to Jiff ([#369](https://github.com/microsoft/ox-tools/pull/369))

## [0.7.0] - 2026-11-19

- 🐛 Bug Fixes

  - cargo-gamma: strengthen admission proofs and compiler isolation ([#367](https://github.com/microsoft/ox-tools/pull/367))
  - cargo-gamma: close actual scheduled mutation gaps ([#359](https://github.com/microsoft/ox-tools/pull/359))
  - stabilize scheduled checks and close Linux mutation coverage gaps ([#357](https://github.com/microsoft/ox-tools/pull/357))

## [0.6.0] - 2026-11-06

- 🐛 Bug Fixes

  - cargo-gamma: replace previous reports when a run selects no mutants ([#345](https://github.com/microsoft/ox-tools/pull/345))

## [0.5.0] - 2026-11-04

- ✨ Features

  - cargo-gamma: promote hints after runs

- ✔️ Tasks

  - update dependencies, build tools, actions, and Rust ([#330](https://github.com/microsoft/ox-tools/pull/330))

- 🧩 Miscellaneous

  - Adopt cargo-gamma in Anvil and remediate campaign survivors ([#327](https://github.com/microsoft/ox-tools/pull/327))

## [0.4.0] - 2026-10-28

- ✨ Features

  - cargo-gamma: enforce memory ceilings on macOS by sampling ([#249](https://github.com/microsoft/ox-tools/pull/249))
  - cargo-gamma: filter mutants by regex ([#242](https://github.com/microsoft/ox-tools/pull/242))
  - cargo-anvil: roll out released-surface coverage
  - cargo-gamma: improve campaign reliability and mutation detection ([#282](https://github.com/microsoft/ox-tools/pull/282))

- 🐛 Bug Fixes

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

  - preserve nonzero measured baselines ([#238](https://github.com/microsoft/ox-tools/pull/238))
  - address post-merge review feedback ([#236](https://github.com/microsoft/ox-tools/pull/236))
  - exclude test modules from coverage ([#229](https://github.com/microsoft/ox-tools/pull/229))
  - skip bin-only doctest scopes ([#218](https://github.com/microsoft/ox-tools/pull/218))
  - support standalone toolchains in environment tests ([#194](https://github.com/microsoft/ox-tools/pull/194))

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
