# Changelog

## [Unreleased]

## [0.10.0] - 2026-12-30

- ✨ Features

  - cargo-gamma: add layered hints, cleanup, and weighted shards ([#547](https://github.com/microsoft/ox-tools/pull/547))

## [0.9.3] - 2026-12-17

- 🐛 Bug Fixes

  - cargo-gamma: preserve cfg context in macro shadowing ([#510](https://github.com/microsoft/ox-tools/pull/510))
  - cargo-gamma: bound schemas and resolve deferred regressions ([#507](https://github.com/microsoft/ox-tools/pull/507))

- ⚡ Performance

  - cargo-gamma: reduce repeated work in mutation test runs ([#476](https://github.com/microsoft/ox-tools/pull/476))

## [0.9.1] - 2026-12-10

- ✨ Features

  - cargo-anvil: use cargo-spellotron 0.1.1 and cargo-gamma 0.9.0 ([#448](https://github.com/microsoft/ox-tools/pull/448))

- ✔️ Tasks

  - cargo-gamma: release v0.9.1 and backfill changelogs
  - set 100% coverage requirement, add missing tests and coverage exclusion ([#447](https://github.com/microsoft/ox-tools/pull/447))

## [0.9.0] - 2026-12-04

- 🐛 Bug Fixes

  - cargo-gamma: keep large mutation schemas compilable ([#430](https://github.com/microsoft/ox-tools/pull/430))

- ⚡ Performance

  - accelerate runtime analysis and enforce Loom coverage ([#412](https://github.com/microsoft/ox-tools/pull/412))

- ✔️ Tasks

  - update Anvil to cargo-gamma 0.8.0 ([#400](https://github.com/microsoft/ox-tools/pull/400))

## [0.8.0] - 2026-11-24

- ✨ Features

  - cargo-anvil: add cargo-unused-deps check ([#378](https://github.com/microsoft/ox-tools/pull/378))

- 🐛 Bug Fixes

  - cargo-gamma: address audit findings ([#381](https://github.com/microsoft/ox-tools/pull/381))

## [0.7.0] - 2026-11-19

- 🐛 Bug Fixes

  - cargo-gamma: strengthen admission proofs and compiler isolation ([#367](https://github.com/microsoft/ox-tools/pull/367))
  - stabilize scheduled checks and close Linux mutation coverage gaps ([#357](https://github.com/microsoft/ox-tools/pull/357))

## [0.6.0] - 2026-11-06

- ✨ Features

  - gamma: add ControlFlow and Ordering mutators ([#342](https://github.com/microsoft/ox-tools/pull/342))

- ✔️ Tasks

  - update dependencies, build tools, actions, and Rust ([#330](https://github.com/microsoft/ox-tools/pull/330))

- 🧩 Miscellaneous

  - Adopt cargo-gamma in Anvil and remediate campaign survivors ([#327](https://github.com/microsoft/ox-tools/pull/327))

## [0.4.0] - 2026-10-28

- ✨ Features

  - cargo-gamma: add remainder and addition-assignment substitutions ([#245](https://github.com/microsoft/ox-tools/pull/245))
  - cargo-gamma: improve campaign reliability and mutation detection ([#282](https://github.com/microsoft/ox-tools/pull/282))

- 🐛 Bug Fixes

  - cargo-gamma: mutate comparisons in match guards ([#246](https://github.com/microsoft/ox-tools/pull/246))

- ✔️ Tasks

  - clean up cargo-deny warnings without narrowing license policy ([#287](https://github.com/microsoft/ox-tools/pull/287))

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
