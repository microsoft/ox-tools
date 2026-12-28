# Changelog

## [Unreleased]

## [0.9.1] - 2026-12-10

- ✨ Features

  - cargo-anvil: use cargo-spellotron 0.1.1 and cargo-gamma 0.9.0 ([#448](https://github.com/microsoft/ox-tools/pull/448))

- ✔️ Tasks

  - cargo-gamma: release v0.9.1 and backfill changelogs
  - set 100% coverage requirement, add missing tests and coverage exclusion ([#447](https://github.com/microsoft/ox-tools/pull/447))

## [0.9.0] - 2026-12-04

- ⚡ Performance

  - accelerate runtime analysis and enforce Loom coverage ([#412](https://github.com/microsoft/ox-tools/pull/412))

## [0.8.0] - 2026-11-24

- 🐛 Bug Fixes

  - cargo-gamma: address audit findings ([#381](https://github.com/microsoft/ox-tools/pull/381))

## [0.7.0] - 2026-11-19

- 🐛 Bug Fixes

  - cargo-gamma: strengthen admission proofs and compiler isolation ([#367](https://github.com/microsoft/ox-tools/pull/367))
  - stabilize scheduled checks and close Linux mutation coverage gaps ([#357](https://github.com/microsoft/ox-tools/pull/357))

## [0.6.0] - 2026-11-06

- ✨ Features

  - cargo-gamma: cover nextest test processes on macOS ([#332](https://github.com/microsoft/ox-tools/pull/332))

- ✔️ Tasks

  - update dependencies, build tools, actions, and Rust ([#330](https://github.com/microsoft/ox-tools/pull/330))

## [0.4.0] - 2026-10-28

- ✨ Features

  - cargo-gamma: enforce memory ceilings on macOS by sampling ([#249](https://github.com/microsoft/ox-tools/pull/249))
  - cargo-gamma: improve campaign reliability and mutation detection ([#282](https://github.com/microsoft/ox-tools/pull/282))

- 🐛 Bug Fixes

  - cargo-gamma: handle macOS process group cleanup and CLI builds ([#240](https://github.com/microsoft/ox-tools/pull/240))

- 🧩 Miscellaneous

  - Kill a bunch of mutants ([#315](https://github.com/microsoft/ox-tools/pull/315))

## [0.3.0] - 2026-10-12

- ✨ Features

  - resume interrupted campaigns and streamline mutant testing ([#248](https://github.com/microsoft/ox-tools/pull/248))
  - improve campaign scheduling and UX ([#208](https://github.com/microsoft/ox-tools/pull/208))
  - optimize campaigns and harden mutation results ([#198](https://github.com/microsoft/ox-tools/pull/198))
  - optimize mutation campaigns ([#187](https://github.com/microsoft/ox-tools/pull/187))

- 🐛 Bug Fixes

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
