# Changelog

## [Unreleased]

## [0.39.0] - 2026-12-29

- ✨ Features

  - cargo-anvil: update unique target names gate
  - cargo-anvil: reject colliding workspace target outputs

- 🐛 Bug Fixes

  - cargo-anvil: preserve merged release notes
  - cargo-anvil: retain deferred recipe retirements
  - cargo-anvil: couple the recipe entry point
  - cargo-anvil: address generated recipe review
  - cargo-anvil: tolerate unreadable proposal aliases
  - cargo-anvil: select matching proposal sidecars
  - cargo-anvil: resolve proposal and compiler aliases
  - cargo-anvil: track unresolved recipe proposals
  - cargo-anvil: preserve coupled recipe revisions
  - cargo-anvil: distinguish case-sensitive retired files
  - cargo-anvil: preserve renamed recipe tracking
  - cargo-anvil: preserve exact recipe ownership baselines
  - cargo-anvil: retain case-renamed recipe checksums
  - cargo-anvil: transfer case-only recipe ownership
  - cargo-anvil: retain pending coupled recipe holds
  - cargo-anvil: scope coupled recipe holds to upgrades
  - cargo-anvil: keep coupled recipe proposals compatible
  - cargo-anvil: recover coupled recipe updates
  - cargo-anvil: preserve coupled recipe upgrades
  - cargo-anvil: address review of the unique-target-names gate
  - cargo-anvil: provision the checker in recipe tests

- ✔️ Tasks

  - cargo-anvil: update 0.38.0 coverage notes
  - cargo-anvil: update 0.38.0 Miri scope notes
  - cargo-anvil: update 0.38.0 Miri notes
  - cargo-anvil: update 0.38.0 retirement notes
  - cargo-anvil: update 0.38.0 entry-point notes
  - cargo-anvil: update 0.38.0 review notes
  - cargo-anvil: update 0.38.0 fallback notes
  - cargo-anvil: update 0.38.0 sidecar notes
  - cargo-anvil: update 0.38.0 alias notes
  - cargo-anvil: update 0.38.0 proposal notes
  - cargo-anvil: update 0.38.0 coupling notes
  - cargo-anvil: update 0.38.0 retirement notes
  - cargo-anvil: update 0.38.0 tracking notes
  - cargo-anvil: update 0.38.0 ownership notes
  - cargo-anvil: update 0.38.0 checksum notes
  - cargo-anvil: update 0.38.0 case-rename notes
  - cargo-anvil: update 0.38.0 coupling notes
  - cargo-anvil: update 0.38.0 upgrade notes
  - cargo-anvil: update 0.38.0 compatibility notes
  - cargo-anvil: update 0.38.0 recovery notes

- Merge

  - synchronize with main

## [0.38.0] - 2026-12-29

- ⚠️ Breaking

  - cargo-anvil: consolidate test review rules into writing-tests skill ([#500](https://github.com/microsoft/ox-tools/pull/500))

- ✨ Features

  - cargo-anvil: update unique target names gate
  - cargo-anvil: install catalog tools using >= minimum versions ([#537](https://github.com/microsoft/ox-tools/pull/537))
  - cargo-anvil: honor Cargo source redirection in binstall and containers ([#526](https://github.com/microsoft/ox-tools/pull/526))
  - cargo-anvil: reject colliding workspace target outputs

- 🐛 Bug Fixes

  - cargo-anvil: retain deferred recipe retirements
  - cargo-anvil: couple the recipe entry point
  - cargo-anvil: address generated recipe review
  - cargo-anvil: tolerate unreadable proposal aliases
  - cargo-anvil: select matching proposal sidecars
  - cargo-anvil: resolve proposal and compiler aliases
  - cargo-anvil: track unresolved recipe proposals
  - cargo-anvil: preserve coupled recipe revisions
  - cargo-anvil: distinguish case-sensitive retired files
  - cargo-anvil: preserve renamed recipe tracking
  - cargo-anvil: preserve exact recipe ownership baselines
  - cargo-anvil: retain case-renamed recipe checksums
  - cargo-anvil: transfer case-only recipe ownership
  - cargo-anvil: retain pending coupled recipe holds
  - cargo-anvil: scope coupled recipe holds to upgrades
  - cargo-anvil: keep coupled recipe proposals compatible
  - cargo-anvil: recover coupled recipe updates
  - cargo-anvil: preserve coupled recipe upgrades
  - cargo-anvil: support Cargo workspaces in non-root repo directories ([#493](https://github.com/microsoft/ox-tools/pull/493))
  - cargo-anvil: address review of the unique-target-names gate
  - cargo-anvil: provision the checker in recipe tests

- ✔️ Tasks

  - cargo-anvil: update 0.38.0 coverage notes
  - cargo-anvil: update 0.38.0 Miri scope notes
  - cargo-anvil: update 0.38.0 Miri notes
  - cargo-anvil: update 0.38.0 retirement notes
  - cargo-anvil: update 0.38.0 entry-point notes
  - cargo-anvil: update 0.38.0 review notes
  - cargo-anvil: update 0.38.0 fallback notes
  - cargo-anvil: update 0.38.0 sidecar notes
  - cargo-anvil: update 0.38.0 alias notes
  - cargo-anvil: update 0.38.0 proposal notes
  - cargo-anvil: update 0.38.0 coupling notes
  - cargo-anvil: update 0.38.0 retirement notes
  - cargo-anvil: update 0.38.0 tracking notes
  - cargo-anvil: update 0.38.0 ownership notes
  - cargo-anvil: update 0.38.0 checksum notes
  - cargo-anvil: update 0.38.0 case-rename notes
  - cargo-anvil: update 0.38.0 coupling notes
  - cargo-anvil: update 0.38.0 upgrade notes
  - cargo-anvil: update 0.38.0 compatibility notes
  - cargo-anvil: update 0.38.0 recovery notes

## [0.37.0] - 2026-12-22

- ✨ Features

  - cargo-anvil: install catalog tools with inclusive >= minimum versions

- 🐛 Bug Fixes

  - cargo-anvil: support Cargo workspaces in non-root repo directories ([#493](https://github.com/microsoft/ox-tools/pull/493))

- 📚 Documentation

  - cargo-anvil: note minimum-versioned Cargo tools in container docs

## [0.36.0] - 2026-12-22

- ✨ Features

  - cargo-anvil: forward host Cargo config and fall back to cargo install on binstall failure

- 🐛 Bug Fixes

  - cargo-anvil: support Cargo workspaces in non-root repo directories ([#493](https://github.com/microsoft/ox-tools/pull/493))

## [0.35.5] - 2026-12-18

- 🐛 Bug Fixes

  - cargo-anvil: preserve literal extension bodies and portable paths
  - cargo-anvil: preserve native workspace manifest identities
  - cargo-anvil: preserve literal workspace cache inputs
  - cargo-anvil: retain nested Spellotron word-list references
  - cargo-anvil: quote recursive Just invocations and reject rooted globs
  - cargo-anvil: render workspace tokens only from original templates
  - cargo-anvil: remove obsolete dependency and redundant fallback
  - cargo-anvil: honor Cargo membership and ancestor inputs
  - cargo-anvil: preserve adopter Just directory settings at root
  - cargo-anvil: preserve implicit workspace members and cache inputs
  - cargo-anvil: preserve nested workspace shared inputs
  - cargo-anvil: bootstrap nested ADO workspace toolchains
  - cargo-anvil: preserve nested impact and explicit members
  - cargo-anvil: preserve excluded workspace subtrees
  - cargo-anvil: exclude non-Rust changes from mutation diffs
  - cargo-anvil: preserve nested setup roots and cover workspace discovery
  - cargo-anvil: anchor shared mutation diff paths
  - cargo-anvil: preserve repository diffs and root package members
  - cargo-anvil: resolve effective nested workspace members
  - cargo-anvil: refuse duplicate nested predecessor installations
  - cargo-anvil: preserve repository scope in nested workspace checks
  - cargo-anvil: anchor downstream pipeline execution to the checkout
  - cargo-anvil: run generated checks in the discovered workspace
  - cargo-anvil: discover nested workspaces from the repository root

- 📚 Documentation

  - cargo-anvil: complete nested workspace recovery guidance
  - cargo-anvil: disclose nested Gamma report locations

- ♻️ Code Refactoring

  - cargo-anvil: reuse validated member prefix discovery

- Merge

  - preserve nested workspace behavior with current main
  - reconcile nested workspace support with current main

## [0.35.4] - 2026-12-18

- 🐛 Bug Fixes

  - cargo-anvil: pin cargo-gamma 0.9.3

## [0.35.3] - 2026-12-16

- 🐛 Bug Fixes

  - cargo-anvil: wait for impact files before scoped checks read them

## [0.35.2] - 2026-12-15

- 🐛 Bug Fixes

  - cargo-anvil: quote mutation diff arguments correctly on Windows

## [0.35.1] - 2026-12-14

- 🐛 Bug Fixes

  - cargo-anvil: pin cargo-gamma 0.9.2 and cargo-unused-deps 0.3.4

- ✔️ Tasks

  - cargo-anvil: generate 0.34.1 changelog

## [0.35.0] - 2026-12-14

- ✨ Features

  - cargo-anvil: add exhaustive scheduled Miri cfg

- 🐛 Bug Fixes

  - cargo-anvil: forward Miri nightly override
  - cargo-anvil: propagate Miri impact mode
  - cargo-anvil: reuse Miri impact selection
  - cargo-anvil: avoid empty encoded Miri argument
  - cargo-anvil: centralize Miri flag dispatch
  - cargo-anvil: preserve encoded Miri profile cfgs
  - cargo-anvil: handle empty encoded Rust flags
  - cargo-anvil: preserve encoded Rust flags
  - cargo-anvil: validate scheduled tools before Miri
  - cargo-anvil: preserve Loom flags in scheduled analysis

- 📚 Documentation

  - cargo-anvil: clarify scheduled Miri cfg behavior
  - cargo-anvil: document exhaustive cfg allowlist
  - cargo-anvil: keep native test inputs exhaustive
  - cargo-anvil: regenerate README

- ♻️ Code Refactoring

  - cargo-anvil: select scheduled Miri wrapper directly

## [0.34.0] - 2026-12-11

- ⚠️ Breaking

  - cargo-anvil: upgrade Just 1.51/1.52 to 1.53.0 or newer

- ✨ Features

  - cargo-anvil: add non-blocking PR release validation

## [0.33.6] - 2026-12-10

- 🐛 Bug Fixes

  - cargo-anvil: consume Spellotron repository-boundary fix

- ✔️ Tasks

  - cargo-anvil: prepare 0.33.5 and regenerate catalog outputs

## [0.33.5] - 2026-12-09

- 🐛 Bug Fixes

  - cargo-anvil: normalize Git remote hostnames in backend detection
  - cargo-anvil: preserve Miri profile flags across cargo-each dispatch ([#458](https://github.com/microsoft/ox-tools/pull/458))
  - cargo-anvil: align CodeQL actions and prepare 0.33.3 ([#425](https://github.com/microsoft/ox-tools/pull/425))

## [0.33.4] - 2026-12-09

- 🐛 Bug Fixes

  - cargo-anvil: flag test-only build script scaffolding ([#424](https://github.com/microsoft/ox-tools/pull/424))
  - cargo-anvil: pin cargo-unused-deps 0.3.3 ([#465](https://github.com/microsoft/ox-tools/pull/465))
  - cargo-anvil: preserve Miri profile environment across dispatch

- ✔️ Tasks

  - cargo-anvil: merge main and reconcile 0.33.3 catalog
  - cargo-anvil: merge main and reconcile 0.33.2 catalog
  - cargo-anvil: merge main and reconcile 0.33.1 catalog
  - cargo-anvil: merge main and reconcile 0.32.3 catalog
  - cargo-anvil: merge main and reconcile patch version
  - cargo-anvil: release 0.32.1 and regenerate Miri recipes

## [0.33.3] - 2026-12-09

- 🐛 Bug Fixes

  - cargo-anvil: align CodeQL SARIF upload with v4.39.5
  - cargo-anvil: flag test-only build script scaffolding ([#424](https://github.com/microsoft/ox-tools/pull/424))
  - cargo-anvil: pin cargo-unused-deps 0.3.3 ([#465](https://github.com/microsoft/ox-tools/pull/465))

## [0.33.2] - 2026-12-09

- 🐛 Bug Fixes

  - cargo-anvil: require isolated test resources or serial_test
  - cargo-anvil: flag test-only build script scaffolding
  - cargo-anvil: pin cargo-unused-deps 0.3.3 ([#465](https://github.com/microsoft/ox-tools/pull/465))

- 📚 Documentation

  - cargo-anvil: scope test setup guidance to Cargo build scripts

## [0.33.1] - 2026-12-08

- 🐛 Bug Fixes

  - cargo-anvil: pin cargo-unused-deps 0.3.3

## [0.33.0] - 2026-12-08

- ⚠️ Breaking

  - cargo-anvil: replace cargo-spellcheck with cargo-spellotron 0.1.1; move spellcheck.toml settings and .spelling words into spellotron.toml word-files; use cargo-gamma 0.9.0

## [0.32.2] - 2026-12-08

- ✔️ Tasks

  - cargo-anvil: release 0.32.1 and regenerate check routing

- 🔄 Continuous Integration

  - cargo-anvil: remove redundant audit from default groups

## [0.32.1] - 2026-12-07

- ✨ Features

  - cargo-anvil: manage Codecov configuration and manual notifications ([#423](https://github.com/microsoft/ox-tools/pull/423))
  - cargo-anvil: run PR Miri when unsafe Rust code is touched ([#443](https://github.com/microsoft/ox-tools/pull/443))

- 🐛 Bug Fixes

  - cargo-anvil: recover impact analysis with invalid baselines

## [0.32.0] - 2026-12-07

- ✨ Features

  - cargo-anvil: use Codecov manual notification trigger
  - cargo-anvil: coordinate Codecov notifications

- 🐛 Bug Fixes

  - cargo-anvil: check catalog Codecov ownership before workflow guard
  - cargo-anvil: require built-in PR and scheduled workflows for manual Codecov trigger
  - cargo-anvil: simplify Codecov suffix preservation
  - cargo-anvil: replace Codecov flow mappings safely
  - cargo-anvil: resolve Codecov parent casing
  - cargo-anvil: harden Codecov policy migration
  - cargo-anvil: cover Codecov refusal paths
  - cargo-anvil: reject incomplete Codecov predicates
  - cargo-anvil: preserve Codecov migration invariants
  - cargo-anvil: use spellcheck-safe Codecov docs
  - cargo-anvil: finish Codecov review fixes
  - cargo-anvil: harden Codecov policy migration

- ✔️ Tasks

  - cargo-anvil: merge main and regenerate 0.31.0
  - cargo-anvil: merge main and regenerate 0.30.0
  - cargo-anvil: merge main and regenerate 0.30.0
  - cargo-anvil: merge main and regenerate 0.30.0
  - cargo-anvil: merge main and regenerate 0.30.0
  - cargo-anvil: merge main and regenerate 0.30.0
  - cargo-anvil: merge main and regenerate 0.30.0
  - cargo-anvil: merge main and regenerate 0.30.0
  - cargo-anvil: record refusal coverage fix
  - cargo-anvil: record predicate fixes
  - cargo-anvil: update 0.30.0 release notes
  - cargo-anvil: release v0.30.0

- ♻️ Code Refactoring

  - cargo-anvil: manage codecov.yml as a standard owned file
  - cargo-anvil: inline Codecov suffix boundary

## [0.31.0] - 2026-12-04

- ✨ Features

  - cargo-anvil: add conditional pr-miri check for unsafe Rust changes

## [0.30.0] - 2026-12-04

- ⚠️ Breaking

  - cargo-anvil: move runtime analysis checks to scheduled builds

- ✨ Features

  - cargo-anvil: enable verbose Just logging in CI ([#428](https://github.com/microsoft/ox-tools/pull/428))

- ✔️ Tasks

  - cargo-anvil: refresh 0.30.0 changelog after merging main
  - cargo-anvil: release 0.30.0 and regenerate Anvil artifacts

- 🧩 Miscellaneous

  - Merge branch 'main' into u/sasaares/laughing-enigma
  - Merge branch 'main' into u/sasaares/laughing-enigma

## [0.29.12] - 2026-12-03

- 🐛 Bug Fixes

  - cargo-anvil: repair generated container setup ([#408](https://github.com/microsoft/ox-tools/pull/408))
  - cargo-anvil: repair container bootstrap and preserve unscoped impact

- 📚 Documentation

  - cargo-anvil: remove obsolete unstable Just requirement

- ✔️ Tasks

  - cargo-anvil: regenerate bootstrap fixes for 0.29.7

- 🧩 Miscellaneous

  - Merge main's container setup repair and regenerate cargo-anvil 0.29.8

## [0.29.11] - 2026-12-02

- 🐛 Bug Fixes

  - cargo-anvil: format per package without impact analysis ([#426](https://github.com/microsoft/ox-tools/pull/426))

- ⚡ Performance

  - accelerate runtime analysis and enforce Loom coverage ([#412](https://github.com/microsoft/ox-tools/pull/412))

- 📚 Documentation

  - cargo-anvil: name cargo-audit execution groups

- ✔️ Tasks

  - cargo-anvil: regenerate split deny check artifacts
  - cargo-anvil: release 0.28.0 and regenerate scheduled deny routing

- 🔄 Continuous Integration

  - cargo-anvil: retain advisory-independent deny checks in PRs
  - cargo-anvil: move cargo-deny to scheduled checks

- 🧩 Miscellaneous

  - Merge main and preserve deny split with Loom runtime improvements
  - Merge main and preserve deny split with per-package formatting
  - Merge main and preserve deny split with source-qualified selectors
  - Merge main and regenerate cargo-anvil 0.29.7 metadata
  - Merge main and preserve deny split with coverage-gate 0.7.6
  - Merge main and preserve deny split with workspace-wide checks
  - Merge main and preserve deny split with test-feature checks
  - Merge main and preserve deny split with gamma 0.8.0
  - Merge main and preserve deny split with portable recipes
  - Merge main and preserve deny split with unused-deps checks
  - Merge main and preserve deny split with disk diagnostics
  - Merge main and preserve cargo-deny advisory split
  - Merge main and reconcile cargo-anvil 0.29.0 catalog

## [0.29.7] - 2026-12-02

- 🐛 Bug Fixes

  - cargo-anvil: preserve 0.29.4 release notes
  - cargo-anvil: keep delta worktrees writable
  - cargo-anvil: require Just 1.51
  - cargo-anvil: escape Windows binstall paths
  - cargo-anvil: invoke configured binstall on Windows
  - cargo-anvil: inspect imported Just settings
  - cargo-anvil: address bootstrap review feedback
  - cargo-anvil: validate container bootstrap contracts
  - cargo-anvil: repair generated container setup

- ⚡ Performance

  - accelerate runtime analysis and enforce Loom coverage ([#412](https://github.com/microsoft/ox-tools/pull/412))

- 📚 Documentation

  - cargo-anvil: refresh 0.28.6 release notes

- ✔️ Tasks

  - cargo-anvil: release 0.29.6 catalog
  - cargo-anvil: synchronize 0.29.4 catalog

- ♻️ Code Refactoring

  - cargo-anvil: remove unstable Just requirement

- 🧩 Miscellaneous

  - Merge main into fix-anvil-container-bootstrap
  - Merge main into fix-anvil-container-bootstrap
  - Merge main into fix-anvil-container-bootstrap
  - Merge origin/main into fix-anvil-container-bootstrap
  - Merge origin/main into fix-anvil-container-bootstrap
  - Merge origin/main into fix-anvil-container-bootstrap

## [0.29.6] - 2026-12-02

- 🐛 Bug Fixes

  - cargo-anvil: preserve the runtime-analysis CI job layout

- ⚡ Performance

  - shorten runtime analysis without truncating model exploration

- ✔️ Tasks

  - cargo-anvil: prepare 0.29.1 runtime-analysis catalog

- 🧩 Miscellaneous

  - Merge main and regenerate the runtime-analysis catalog as 0.29.5
  - Align runtime-analysis tests with repository policy

## [0.29.5] - 2026-12-01

- 🐛 Bug Fixes

  - cargo-anvil: format per package without impact analysis
  - cargo-anvil: adopt source-qualified Cargo Each selectors ([#410](https://github.com/microsoft/ox-tools/pull/410))

## [0.29.4] - 2026-11-30

- 🐛 Bug Fixes

  - cargo-anvil: qualify Cargo package selectors by source

- ⚡ Performance

  - cargo-anvil: run lightweight checks workspace-wide ([#406](https://github.com/microsoft/ox-tools/pull/406))

- 📚 Documentation

  - cargo-anvil: describe selectors in present tense

- ✔️ Tasks

  - cargo-anvil: adopt cargo-coverage-gate 0.7.6 ([#411](https://github.com/microsoft/ox-tools/pull/411))
  - cargo-anvil: prepare 0.29.1 catalog artifacts

- 🧩 Miscellaneous

  - Merge main and regenerate cargo-anvil 0.29.3 catalog
  - Merge main and reconcile cargo-anvil catalog version

## [0.29.3] - 2026-11-30

- 🐛 Bug Fixes

  - cargo-anvil: reconcile catalog release with main
  - cargo-anvil: remove non-container PowerShell dependency

- ⚡ Performance

  - cargo-anvil: run lightweight checks workspace-wide ([#406](https://github.com/microsoft/ox-tools/pull/406))

- 🧩 Miscellaneous

  - Merge main and reconcile cargo-anvil 0.29.2 release metadata

## [0.29.2] - 2026-11-27

- ✔️ Tasks

  - cargo-anvil: prepare 0.29.1 collector pin update
  - cargo-anvil: adopt cargo-coverage-gate 0.7.6

## [0.29.1] - 2026-11-27

- ✨ Features

  - cargo-anvil: guard publishable crates against test features ([#385](https://github.com/microsoft/ox-tools/pull/385))

- ✔️ Tasks

  - update Anvil to cargo-gamma 0.8.0 ([#400](https://github.com/microsoft/ox-tools/pull/400))

## [0.29.0] - 2026-11-27

- ✨ Features

  - cargo-anvil: guard publishable crates against test features

- ✔️ Tasks

  - update Anvil to cargo-gamma 0.8.0 ([#400](https://github.com/microsoft/ox-tools/pull/400))

## [0.28.5] - 2026-11-26

- 🐛 Bug Fixes

  - cargo-anvil: align coverage CI dev and test debug profiles
  - cargo-anvil: reduce coverage CI debug artifact size

- ✔️ Tasks

  - Update anvil to use cargo-gamma 0.8.0

## [0.28.4] - 2026-11-26

- ♻️ Code Refactoring

  - cargo-anvil: delegate impact snapshots to cargo-delta
  - cargo-anvil: use portable spellcheck helpers

- 🎨 Styling

  - cargo-anvil: name the impact skip prefix explicitly

## [0.28.3] - 2026-11-25

- ✨ Features

  - cargo-anvil: run cargo-unused-deps in pr-fast

## [0.28.2] - 2026-11-25

- ✨ Features

  - cargo-anvil: add cargo-unused-deps check ([#378](https://github.com/microsoft/ox-tools/pull/378))
  - cargo-anvil: report disk usage at the end of CI jobs

- 🐛 Bug Fixes

  - cargo-anvil: reconcile disk diagnostics with new catalog release
  - cargo-anvil: preserve final diagnostics across consolidation
  - cargo-anvil: simplify final disk reports to one native command

- ✔️ Tasks

  - cargo-anvil: release disk diagnostics catalog as 0.26.1

## [0.28.1] - 2026-11-24

- ✨ Features

  - cargo-anvil: add cargo-unused-deps check ([#378](https://github.com/microsoft/ox-tools/pull/378))

- 🐛 Bug Fixes

  - harden cargo-gamma and require 0.7.0 for Anvil mutation checks

## [0.28.0] - 2026-11-23

- ✨ Features

  - cargo-anvil: add cargo-unused-deps check ([#378](https://github.com/microsoft/ox-tools/pull/378))

## [0.27.0] - 2026-11-23

- ⚠️ Breaking

  - cargo-anvil: narrow public setup recipes
  - cargo-anvil: remove SemVer advisory check

- ✨ Features

  - cargo-anvil: release v0.27.0
  - cargo-anvil: expose individual recipe sections
  - cargo-anvil: expose per-check artifacts
  - cargo-anvil: run Miri artifacts with cargo-each
  - cargo-anvil: split generated recipe roles
  - cargo-anvil: release v0.20.0
  - cargo-anvil: consolidate generated infrastructure

- 🐛 Bug Fixes

  - cargo-anvil: hide scoped group setup recipes
  - cargo-anvil: narrow generated path visibility
  - cargo-anvil: defer MSRV resolution until setup
  - cargo-anvil: install mutation impact driver
  - cargo-anvil: plan legacy manifest retirement
  - cargo-anvil: update manifest references
  - cargo-anvil: repair setup prerequisites
  - cargo-anvil: align generated contracts
  - cargo-anvil: avoid macro doc warnings
  - cargo-anvil: consolidate release version
  - cargo-anvil: validate nightly component artifacts
  - cargo-anvil: align generated edit guidance
  - cargo-anvil: avoid nested Just in scheduled CI
  - cargo-anvil: keep root MSRV with containers
  - cargo-anvil: preserve consolidated update engine
  - cargo-anvil: preserve merged recipe behavior
  - cargo-anvil: keep setup independent of workspace tools
  - cargo-anvil: decouple tool installs from workspace toolchain
  - cargo-anvil: bootstrap cargo-each before recipe evaluation
  - cargo-anvil: allow rich recipe help
  - cargo-anvil: collapse unreleased version bumps
  - cargo-anvil: retain consolidated impact action path
  - cargo-anvil: require cargo-each 0.7.0
  - cargo-anvil: reconcile consolidation with current main

- 📚 Documentation

  - cargo-anvil: clarify formatting impact scope
  - cargo-anvil: remove standalone verification guide
  - cargo-anvil: narrow design updates to changed contracts
  - cargo-anvil: simplify generated recipe help

- ♻️ Code Refactoring

  - cargo-anvil: compose whole source sections
  - cargo-anvil: align recipe source layout
  - cargo-anvil: name mutation skip prefix clearly
  - cargo-anvil: streamline generated guidance
  - cargo-anvil: simplify Miri recipe flow
  - cargo-anvil: clarify Miri recipe commands
  - cargo-anvil: remove root MSRV PowerShell
  - cargo-anvil: keep helpers recipes private
  - cargo-anvil: mark hidden recipes private
  - cargo-anvil: unify example target selection
  - cargo-anvil: make README checks shell-free
  - cargo-anvil: make mutants diff shell-free
  - cargo-anvil: make Miri recipes shell-free
  - cargo-anvil: remove portable recipe PowerShell

- 🧩 Miscellaneous

  - Merge follower updates into cargo-anvil consolidation
  - Merge current main into cargo-anvil consolidation
  - Merge main into consolidate-anvil-files
  - Merge branch 'consolidate-anvil-files' of https://github.com/microsoft/ox-tools into makolnek-microsoft-cargo-anvil-consolidation
  - Update principles
  - Add one more principle
  - Remove implementation plans
  - Add cargo-anvil principles
  - Merge latest main into cargo-anvil consolidation
  - Merge current main into cargo-anvil consolidation
  - Merge current main into cargo-anvil consolidation
  - Merge current main into cargo-anvil consolidation
  - Merge current main into cargo-anvil consolidation
  - Merge current main into cargo-anvil consolidation
  - Merge current main into cargo-anvil consolidation

## [0.26.0] - 2026-11-20

- ⚠️ Breaking

  - cargo-anvil: narrow public setup recipes
  - cargo-anvil: remove SemVer advisory check

- ✨ Features

  - cargo-anvil: expose individual recipe sections
  - cargo-anvil: expose per-check artifacts
  - cargo-anvil: run Miri artifacts with cargo-each
  - cargo-anvil: split generated recipe roles
  - cargo-anvil: release v0.20.0
  - cargo-anvil: consolidate generated infrastructure

- 🐛 Bug Fixes

  - cargo-anvil: align generated contracts
  - cargo-anvil: avoid macro doc warnings
  - cargo-anvil: consolidate release version
  - cargo-anvil: validate nightly component artifacts
  - cargo-anvil: align generated edit guidance
  - cargo-anvil: avoid nested Just in scheduled CI
  - cargo-anvil: keep root MSRV with containers
  - cargo-anvil: preserve consolidated update engine
  - cargo-anvil: preserve merged recipe behavior
  - cargo-anvil: keep setup independent of workspace tools
  - cargo-anvil: decouple tool installs from workspace toolchain
  - cargo-anvil: bootstrap cargo-each before recipe evaluation
  - cargo-anvil: allow rich recipe help
  - cargo-anvil: collapse unreleased version bumps
  - cargo-anvil: retain consolidated impact action path
  - cargo-anvil: require cargo-each 0.7.0
  - cargo-anvil: reconcile consolidation with current main

- 📚 Documentation

  - cargo-anvil: remove standalone verification guide
  - cargo-anvil: narrow design updates to changed contracts
  - cargo-anvil: simplify generated recipe help

- ♻️ Code Refactoring

  - cargo-anvil: compose whole source sections
  - cargo-anvil: align recipe source layout
  - cargo-anvil: name mutation skip prefix clearly
  - cargo-anvil: streamline generated guidance
  - cargo-anvil: simplify Miri recipe flow
  - cargo-anvil: clarify Miri recipe commands
  - cargo-anvil: remove root MSRV PowerShell
  - cargo-anvil: keep helpers recipes private
  - cargo-anvil: mark hidden recipes private
  - cargo-anvil: unify example target selection
  - cargo-anvil: make README checks shell-free
  - cargo-anvil: make mutants diff shell-free
  - cargo-anvil: make Miri recipes shell-free
  - cargo-anvil: remove portable recipe PowerShell

- 🧩 Miscellaneous

  - Add one more principle
  - Remove implementation plans
  - Add cargo-anvil principles
  - Merge latest main into cargo-anvil consolidation
  - Merge current main into cargo-anvil consolidation
  - Merge current main into cargo-anvil consolidation
  - Merge current main into cargo-anvil consolidation
  - Merge current main into cargo-anvil consolidation
  - Merge current main into cargo-anvil consolidation
  - Merge current main into cargo-anvil consolidation

## [0.25.3] - 2026-11-18

- 🐛 Bug Fixes

  - cargo-gamma: strengthen admission proofs and compiler isolation
  - stabilize scheduled checks and close Linux mutation coverage gaps ([#357](https://github.com/microsoft/ox-tools/pull/357))

## [0.25.2] - 2026-11-18

- 🐛 Bug Fixes

  - cargo-gamma: strengthen admission proofs and compiler isolation
  - stabilize scheduled checks and close Linux mutation coverage gaps ([#357](https://github.com/microsoft/ox-tools/pull/357))

## [0.25.1] - 2026-11-06

- 🐛 Bug Fixes

  - cargo-anvil: adopt cargo-coverage-gate 0.7.5 ([#350](https://github.com/microsoft/ox-tools/pull/350))

## [0.25.0] - 2026-11-04

- ⚡ Performance

  - cargo-anvil: streamline PR checks and isolate Linux fuzzing ([#336](https://github.com/microsoft/ox-tools/pull/336))

## [0.23.5] - 2026-11-04

- 🐛 Bug Fixes

  - cargo-anvil: pin cargo-coverage-gate 0.7.4 to preserve workspace package source identities.

## [0.23.4] - 2026-11-03

- ✨ Features

  - cargo-anvil: pin cargo-coverage-gate 0.7.3 ([#329](https://github.com/microsoft/ox-tools/pull/329))

- 🐛 Bug Fixes

  - cargo-anvil: drop test-only PowerShell 7.6 restriction ([#337](https://github.com/microsoft/ox-tools/pull/337))
  - make SemVer checks reproducible with locked API snapshots ([#334](https://github.com/microsoft/ox-tools/pull/334))
  - cargo-anvil: isolate mutation diffs and normalize Git prefixes ([#323](https://github.com/microsoft/ox-tools/pull/323))
  - cargo-anvil: prepare the Miri sysroot during setup

- ✔️ Tasks

  - update dependencies, build tools, actions, and Rust ([#330](https://github.com/microsoft/ox-tools/pull/330))
  - cargo-anvil: refresh release notes for 0.21.1

- 🧩 Miscellaneous

  - Merge main and regenerate cargo-anvil 0.23.3 metadata
  - Merge main and regenerate cargo-anvil 0.23.2 metadata
  - Merge main and synchronize cargo-anvil 0.23.1 catalog metadata
  - Adopt cargo-gamma in Anvil and remediate campaign survivors ([#327](https://github.com/microsoft/ox-tools/pull/327))
  - Merge main and synchronize cargo-anvil 0.22.1 catalog metadata
  - Merge main and synchronize cargo-anvil 0.21.2 metadata

## [0.23.3] - 2026-11-03

- ✨ Features

  - cargo-anvil: pin cargo-coverage-gate 0.7.3 ([#329](https://github.com/microsoft/ox-tools/pull/329))

- 🐛 Bug Fixes

  - make SemVer checks reproducible with locked API snapshots ([#334](https://github.com/microsoft/ox-tools/pull/334))
  - cargo-anvil: isolate mutation diffs and normalize Git prefixes ([#323](https://github.com/microsoft/ox-tools/pull/323))

- ♻️ Code Refactoring

  - cargo-anvil: clarify locked SemVer snapshot policy

- 🧩 Miscellaneous

  - Adopt cargo-gamma in Anvil and remediate campaign survivors ([#327](https://github.com/microsoft/ox-tools/pull/327))

## [0.23.2] - 2026-11-02

- ✨ Features

  - cargo-anvil: pin cargo-coverage-gate 0.7.3 ([#329](https://github.com/microsoft/ox-tools/pull/329))

- 🐛 Bug Fixes

  - make SemVer checks reproducible with locked API snapshots ([#334](https://github.com/microsoft/ox-tools/pull/334))
  - cargo-anvil: isolate mutation diffs and normalize Git prefixes ([#323](https://github.com/microsoft/ox-tools/pull/323))

- ✔️ Tasks

  - update dependencies, build tools, actions, and Rust

- 🧩 Miscellaneous

  - Adopt cargo-gamma in Anvil and remediate campaign survivors ([#327](https://github.com/microsoft/ox-tools/pull/327))

## [0.23.1] - 2026-11-02

- ✨ Features

  - cargo-anvil: pin cargo-coverage-gate 0.7.3 ([#329](https://github.com/microsoft/ox-tools/pull/329))

- 🐛 Bug Fixes

  - cargo-anvil: regenerate merged release v0.22.1
  - cargo-anvil: preserve JSON output when Cargo warns
  - cargo-anvil: release v0.21.2 with locked snapshots
  - cargo-anvil: compare locked API snapshots
  - cargo-anvil: isolate mutation diffs and normalize Git prefixes ([#323](https://github.com/microsoft/ox-tools/pull/323))

- 🧩 Miscellaneous

  - Merge latest main into SemVer reliability branch
  - Adopt cargo-gamma in Anvil and remediate campaign survivors ([#327](https://github.com/microsoft/ox-tools/pull/327))
  - Merge main into SemVer reliability branch

## [0.23.0] - 2026-11-02

- ✨ Features

  - cargo-anvil: pin cargo-coverage-gate 0.7.3 ([#329](https://github.com/microsoft/ox-tools/pull/329))

- 🐛 Bug Fixes

  - cargo-anvil: isolate mutation diffs and normalize Git prefixes ([#323](https://github.com/microsoft/ox-tools/pull/323))

- 🧩 Miscellaneous

  - Adopt cargo-gamma in Anvil and remediate campaign survivors

## [0.22.0] - 2026-11-02

- ✨ Features

  - cargo-anvil: pin coverage-gate 0.7.3

- 🐛 Bug Fixes

  - cargo-anvil: isolate mutation diffs and normalize Git prefixes ([#323](https://github.com/microsoft/ox-tools/pull/323))

- ✔️ Tasks

  - cargo-anvil: refresh 0.23.0 changelog

## [0.21.1] - 2026-10-30

- 🐛 Bug Fixes

  - cargo-anvil: isolate mutation diffs and normalize Git prefixes
  - cargo-anvil: install APRZ 1.2.1 from crates.io ([#313](https://github.com/microsoft/ox-tools/pull/313))

- ✔️ Tasks

  - cargo-anvil: pin cargo-delta 0.5.0 ([#311](https://github.com/microsoft/ox-tools/pull/311))

- 🧩 Miscellaneous

  - Kill a bunch of mutants ([#315](https://github.com/microsoft/ox-tools/pull/315))

## [0.21.0] - 2026-10-29

- ✨ Features

  - cargo-anvil: exclude generated actions from downstream Dependabot updates

- 🐛 Bug Fixes

  - cargo-anvil: retain protected Dependabot configs in ambiguity checks
  - cargo-anvil: bound repeated Dependabot merge lookups
  - cargo-anvil: honor inherited Dependabot exclusions
  - cargo-anvil: preserve YAML job boundaries and refusal ownership
  - cargo-anvil: preserve complete aliased Dependabot exclusions
  - cargo-anvil: preserve Dependabot configuration edge cases
  - cargo-anvil: install APRZ 1.2.1 from crates.io ([#313](https://github.com/microsoft/ox-tools/pull/313))

- ✔️ Tasks

  - cargo-anvil: keep the pending feature release at 0.21.0
  - cargo-anvil: prepare 0.21.1 review fixes release
  - cargo-anvil: prepare 0.21.0 Dependabot integration
  - cargo-anvil: pin cargo-delta 0.5.0 ([#311](https://github.com/microsoft/ox-tools/pull/311))

- 🧩 Miscellaneous

  - Kill a bunch of mutants ([#315](https://github.com/microsoft/ox-tools/pull/315))

## [0.20.3] - 2026-10-29

- ✔️ Tasks

  - cargo-anvil: pin cargo-delta 0.5.0 ([#311](https://github.com/microsoft/ox-tools/pull/311))

- 🧩 Miscellaneous

  - Kill a bunch of mutants ([#315](https://github.com/microsoft/ox-tools/pull/315))

## [0.20.2] - 2026-10-28

- 🐛 Bug Fixes

  - cargo-anvil: use published APRZ 1.2.1
  - cargo-anvil: install APRZ from the fixed parser revision

## [0.20.1] - 2026-10-28

- 🐛 Bug Fixes

  - cargo-anvil: ship github-script 9.0.0, download-artifact 8.0.2 and SHA-pinned sticky comments
  - cargo-anvil: update GitHub action pins
  - cargo-anvil: pin coverage-gate 0.7.2

- ✔️ Tasks

  - cargo-anvil: prepare 0.20.1 catalog release

## [0.20.0] - 2026-10-26

- ✨ Features

  - cargo-anvil: adopt cargo-each 0.6 package selection
  - cargo-anvil: manage JSON array entries ([#283](https://github.com/microsoft/ox-tools/pull/283))

- 🐛 Bug Fixes

  - cargo-anvil: reuse the validated MSRV for package discovery
  - cargo-anvil: skip package discovery when no MSRV is declared
  - cargo-anvil: run examples from the canonical workspace root
  - cargo-anvil: build example specs from manifest paths and fix test shims
  - cargo-anvil: select examples and Miri opt-outs by exact identity
  - cargo-anvil: avoid ambiguous package specs in remaining recipes

- 📚 Documentation

  - cargo-anvil: note coverage still passes name@version specs
  - cargo-anvil: explain shared license allow list

- ✔️ Tasks

  - cargo-anvil: release v0.20.0 after rebasing package selection

- ♻️ Code Refactoring

  - cargo-anvil: drop old-Cargo workarounds and document Cargo 1.93 minimum
  - cargo-anvil: remove obsolete package-name handling

## [0.19.0] - 2026-10-24

- ✨ Features

  - cargo-anvil: manage JSON array entries

- 🐛 Bug Fixes

  - cargo-anvil: stabilize GitHub mutation gate
  - cargo-anvil: repair body-local JSON corruption
  - cargo-anvil: validate projected JSON placement
  - cargo-anvil: sort manifest sections
  - cargo-anvil: preserve changelog history
  - cargo-anvil: address final review feedback
  - cargo-anvil: preserve legacy retirement scanning
  - cargo-anvil: verify generated JSON regions
  - cargo-anvil: validate scanner-only splices
  - cargo-anvil: require active JSON regions
  - cargo-anvil: preserve structural provenance edges
  - cargo-anvil: refuse unmatched XML closes
  - cargo-anvil: refuse incomplete JSON scans
  - cargo-anvil: guard retained JSON syntax
  - cargo-anvil: retain scanner on edited retirement
  - cargo-anvil: harden JSON scanner lifecycle
  - cargo-anvil: persist JSON scanner hosts
  - cargo-anvil: preserve renamed JSON tracking
  - cargo-anvil: scan bare CR line endings
  - cargo-anvil: retain scanner provenance on refusal
  - cargo-anvil: retain JSON scanner provenance
  - cargo-anvil: scan mixed JSON retirement safely
  - cargo-anvil: scan mixed JSON hosts safely
  - cargo-anvil: reject moved JSON regions
  - cargo-anvil: isolate structural JSON scanning
  - cargo-anvil: preserve JSON region provenance
  - cargo-anvil: sequence JSON requirement checks
  - cargo-anvil: validate required JSON entries
  - cargo-anvil: validate composed JSON hosts
  - cargo-anvil: harden JSON array splicing

- 📚 Documentation

  - cargo-anvil: record JSONC parser policy
  - cargo-anvil: clarify JSON retirement provenance

- ♻️ Code Refactoring

  - cargo-anvil: key JSON specs by region
  - cargo-anvil: clarify JSON array invariants

- 🧩 Miscellaneous

  - Merge origin/main into makolnek-microsoft-json-array-regions
  - Merge origin/main into makolnek-microsoft-json-array-regions
  - Merge origin/main into makolnek-microsoft-json-array-regions
  - Merge remote-tracking branch 'origin/main' into makolnek-microsoft-json-array-regions

## [0.18.0] - 2026-10-24

- ✨ Features

  - cargo-anvil: manage JSON array entries

- 🐛 Bug Fixes

  - cargo-anvil: repair body-local JSON corruption
  - cargo-anvil: validate projected JSON placement
  - cargo-anvil: sort manifest sections
  - cargo-anvil: preserve changelog history
  - cargo-anvil: address final review feedback
  - cargo-anvil: preserve legacy retirement scanning
  - cargo-anvil: verify generated JSON regions
  - cargo-anvil: validate scanner-only splices
  - cargo-anvil: require active JSON regions
  - cargo-anvil: preserve structural provenance edges
  - cargo-anvil: refuse unmatched XML closes
  - cargo-anvil: refuse incomplete JSON scans
  - cargo-anvil: guard retained JSON syntax
  - cargo-anvil: retain scanner on edited retirement
  - cargo-anvil: harden JSON scanner lifecycle
  - cargo-anvil: persist JSON scanner hosts
  - cargo-anvil: preserve renamed JSON tracking
  - cargo-anvil: scan bare CR line endings
  - cargo-anvil: retain scanner provenance on refusal
  - cargo-anvil: retain JSON scanner provenance
  - cargo-anvil: scan mixed JSON retirement safely
  - cargo-anvil: scan mixed JSON hosts safely
  - cargo-anvil: reject moved JSON regions
  - cargo-anvil: isolate structural JSON scanning
  - cargo-anvil: preserve JSON region provenance
  - cargo-anvil: sequence JSON requirement checks
  - cargo-anvil: validate required JSON entries
  - cargo-anvil: validate composed JSON hosts
  - cargo-anvil: harden JSON array splicing

- 📚 Documentation

  - cargo-anvil: record JSONC parser policy
  - cargo-anvil: clarify JSON retirement provenance

- ♻️ Code Refactoring

  - cargo-anvil: key JSON specs by region
  - cargo-anvil: clarify JSON array invariants

- 🧩 Miscellaneous

  - Merge origin/main into makolnek-microsoft-json-array-regions
  - Merge origin/main into makolnek-microsoft-json-array-regions
  - Merge origin/main into makolnek-microsoft-json-array-regions
  - Merge remote-tracking branch 'origin/main' into makolnek-microsoft-json-array-regions

## [0.17.0] - 2026-10-23

- ✨ Features

  - cargo-anvil: manage JSON array entries

- 🐛 Bug Fixes

  - cargo-anvil: validate projected JSON placement
  - cargo-anvil: sort manifest sections
  - cargo-anvil: preserve changelog history
  - cargo-anvil: address final review feedback
  - cargo-anvil: preserve legacy retirement scanning
  - cargo-anvil: verify generated JSON regions
  - cargo-anvil: validate scanner-only splices
  - cargo-anvil: require active JSON regions
  - cargo-anvil: preserve structural provenance edges
  - cargo-anvil: refuse unmatched XML closes
  - cargo-anvil: refuse incomplete JSON scans
  - cargo-anvil: guard retained JSON syntax
  - cargo-anvil: retain scanner on edited retirement
  - cargo-anvil: harden JSON scanner lifecycle
  - cargo-anvil: persist JSON scanner hosts
  - cargo-anvil: preserve renamed JSON tracking
  - cargo-anvil: scan bare CR line endings
  - cargo-anvil: retain scanner provenance on refusal
  - cargo-anvil: retain JSON scanner provenance
  - cargo-anvil: scan mixed JSON retirement safely
  - cargo-anvil: scan mixed JSON hosts safely
  - cargo-anvil: reject moved JSON regions
  - cargo-anvil: isolate structural JSON scanning
  - cargo-anvil: preserve JSON region provenance
  - cargo-anvil: sequence JSON requirement checks
  - cargo-anvil: validate required JSON entries
  - cargo-anvil: validate composed JSON hosts
  - cargo-anvil: harden JSON array splicing

- 📚 Documentation

  - cargo-anvil: clarify JSON retirement provenance

- ♻️ Code Refactoring

  - cargo-anvil: key JSON specs by region
  - cargo-anvil: clarify JSON array invariants

- 🧩 Miscellaneous

  - Merge origin/main into makolnek-microsoft-json-array-regions
  - Merge origin/main into makolnek-microsoft-json-array-regions
  - Merge remote-tracking branch 'origin/main' into makolnek-microsoft-json-array-regions

## [0.16.0] - 2026-10-23

- ✨ Features

  - cargo-anvil: execute examples during verification ([#286](https://github.com/microsoft/ox-tools/pull/286))

## [0.15.2] - 2026-10-23

- ✨ Features

  - cargo-anvil: roll out filtered coverage reports

- 🐛 Bug Fixes

  - cargo-anvil: clarify coverage adoption boundaries

- 📚 Documentation

  - cargo-anvil: explain Windows ARM coverage fallback
  - align coverage topology and helper names

- ✔️ Tasks

  - cargo-anvil: prepare 0.15.2 release
  - cargo-anvil: pin coverage gate 0.7.1

- 🧩 Miscellaneous

  - Merge cargo-anvil 0.15.1 from main
  - Merge cargo-deny cleanup from main
  - Merge current main into coverage rollout
  - Merge main into coverage rollout
  - Merge origin/main into anvil coverage rollout

## [0.15.1] - 2026-10-22

- ✨ Features

  - cargo-gamma: improve campaign reliability and mutation detection ([#282](https://github.com/microsoft/ox-tools/pull/282))

- 🐛 Bug Fixes

  - cargo-anvil: hide internal recipes from just listings ([#272](https://github.com/microsoft/ox-tools/pull/272))
  - cargo-anvil: preserve immutable action tags
  - cargo-anvil: synchronize advisory and coverage action pins
  - pass release and container inputs explicitly ([#265](https://github.com/microsoft/ox-tools/pull/265))
  - cargo-anvil: use just_executable for nested invocations ([#266](https://github.com/microsoft/ox-tools/pull/266))

- ⚡ Performance

  - cargo-anvil: keep Miri under 30 minutes ([#279](https://github.com/microsoft/ox-tools/pull/279))

- ✔️ Tasks

  - clean up cargo-deny warnings without narrowing license policy ([#287](https://github.com/microsoft/ox-tools/pull/287))
  - cargo-anvil: prepare 0.15.1 release

- 🧩 Miscellaneous

  - Merge main after #287 and regenerate Anvil
  - Merge main into pin alignment

## [0.15.0] - 2026-10-13

- ✨ Features

  - resume interrupted campaigns and streamline mutant testing ([#248](https://github.com/microsoft/ox-tools/pull/248))
  - support managed TOML array entries ([#235](https://github.com/microsoft/ox-tools/pull/235))
  - support XML managed regions

- ✔️ Tasks

  - release v0.14.0 ([#252](https://github.com/microsoft/ox-tools/pull/252))

- 🧩 Miscellaneous

  - Merge main and harden XML managed regions

## [0.14.1] - 2026-10-15

- 🐛 Bug Fixes

  - restore eager libclang setup ([#262](https://github.com/microsoft/ox-tools/pull/262))

## [0.14.0] - 2026-10-12

- ✨ Features

  - support managed TOML array entries ([#235](https://github.com/microsoft/ox-tools/pull/235))
  - Add `TomlArrayRegionSpec` and `CatalogBuilder::with_toml_array_region`
    so custom catalogs can manage required string entries without owning
    the enclosing TOML array or table. `Catalog::toml_array_path` exposes
    the selector for a region.
  - Preserve repository-owned entries, comments, table headers, and
    surrounding formatting during adoption, updates, and retirement.
    Adoption moves one matching unmanaged string per required entry into
    the managed region; extra copies remain repository-owned.
  - Validate array-host composition before producing an applicable plan.
    Invalid TOML, overlapping ownership, and structural dependencies
    refuse without applying unrelated pending writes.

- Bug Fixes

  - Use unique temporary baseline worktree paths in the generated impact
    recipe to avoid collisions when process IDs are reused. Clean up
    partial baseline checkouts and surface cleanup failures
    ([#248](https://github.com/microsoft/ox-tools/pull/248)).

- Upgrade notes

  - Array regions are opt-in for custom catalogs. Hosts must have a
    `.toml` suffix and use hash comments. Selectors contain literal key
    components through normal TOML tables.
  - Templates must contain at least one string entry and end with a
    comma. Generated compound values, inline-table scaffolding, and
    automatic migration from whole-table regions are not supported.
  - The `.anvil.lock` schema remains version 1. Array selectors contribute
    to custom catalog checksums. The generated impact recipe update also
    changes the built-in catalog checksum; updating generated
    infrastructure follows the existing managed-file ownership rules.

- Dependencies

  - Add `toml_parser` 1.1.3 as a direct dependency for TOML-aware
    managed-region scanning.

## [0.13.0] - 2026-10-08

- ✨ Features

  - Select `.cargo/mutants.<os>.toml` for both mutation recipes when
    present. Platform files replace the default configuration rather
    than overlay it; otherwise normal cargo-mutants discovery applies
    ([#203](https://github.com/microsoft/ox-tools/pull/203)).
  - Extend the generated Copilot code-review skill with
    `.github/skills/code-review/test-review.md`. The guide covers
    deterministic inputs, mocked collaborators, state isolation, exact
    assertions, doctests, tests in examples, runtime limits, Miri, and
    root-cause fixes for flaky tests. Review applies to changed tests,
    not unrelated existing tests
    ([#228](https://github.com/microsoft/ox-tools/pull/228)).
  - Add `anvil-check-all-targets` to the fast PR tier. Check each affected
    package independently with default features and with defaults
    disabled, preventing workspace feature unification from hiding
    missing test or example dependencies
    ([#224](https://github.com/microsoft/ox-tools/pull/224)).

- 🐛 Bug Fixes

  - Filter doctest runs by Cargo's `doctest` capability instead of
    selecting bin-only packages. An empty eligible set is a successful
    no-op. Cache the capability list with impact metadata and fall back
    to locked discovery for older caches or full-workspace paths
    ([#218](https://github.com/microsoft/ox-tools/pull/218),
    [#221](https://github.com/microsoft/ox-tools/pull/221)).
  - Fetch the current GitHub PR title through the REST API so workflow
    reruns validate renamed titles rather than the original event
    payload. Title retrieval failures remain errors
    ([#234](https://github.com/microsoft/ox-tools/pull/234)).
  - Prefer exact path spelling and reject ambiguous case-insensitive
    matches. Report directory-enumeration and permission errors instead
    of treating them as missing files
    ([#221](https://github.com/microsoft/ox-tools/pull/221)).
  - Return dry-run status through the application entry point instead
    of terminating inside the engine. Dirty dry runs still exit with
    failure; clean runs exit successfully
    ([#221](https://github.com/microsoft/ox-tools/pull/221)).
  - Distinguish invalid generated TOML bodies from invalid existing
    hosts and table-ownership conflicts in refusal guidance
    ([#221](https://github.com/microsoft/ox-tools/pull/221)).

- Documentation

  - Clarify generated configuration comments, including empty impact
    reports, coverage opt-outs, and the pinned nightly formatting policy
    ([#223](https://github.com/microsoft/ox-tools/pull/223)).

- Build and maintenance

  - Raise the generated `cargo-each` pin from 0.1.0 to 0.3.0 for the
    package-isolated checks
    ([#224](https://github.com/microsoft/ox-tools/pull/224)).
  - Exclude test-only modules from production coverage
    ([#229](https://github.com/microsoft/ox-tools/pull/229)).
  - Record the crate's coverage floor as 99.86445 percent
    ([#221](https://github.com/microsoft/ox-tools/pull/221)).
  - Expand engine regression and mutation coverage, and refactor
    catalog, manifest, region, and workspace helpers without changing
    the managed-file ownership contract
    ([#208](https://github.com/microsoft/ox-tools/pull/208),
    [#221](https://github.com/microsoft/ox-tools/pull/221)).

## [0.12.0] - 2026-09-18

- ✨ Features

  - split managed lint regions
  - lint empty braced structs

- 🐛 Bug Fixes

  - scope coverage reports to affected packages ([#190](https://github.com/microsoft/ox-tools/pull/190))

- ♻️ Code Refactoring

  - centralize lint overrides

- 🧩 Miscellaneous

  - Merge origin/main into feat/anvil-empty-struct-lint

## [0.11.1] - 2026-09-21

- 🐛 Bug Fixes

  - normalize shell-quoted coverage arguments
  - parse single-quoted llvm-cov paths

## [0.11.0] - 2026-09-17

- 🐛 Bug Fixes

  - scope coverage reports to affected packages

- ✔️ Tasks

  - add 0.10.1 changelog
  - bump version to 0.10.1

## [0.10.0] - 2026-09-16

- ✨ Features

  - pass engine context to image resolver ([#185](https://github.com/microsoft/ox-tools/pull/185))
  - add ADO before and after check hooks ([#183](https://github.com/microsoft/ox-tools/pull/183))
  - make impact cache inputs injectable ([#169](https://github.com/microsoft/ox-tools/pull/169))

- 🐛 Bug Fixes

  - stop writing an unparsable TOML host when a table is hand-written ([#162](https://github.com/microsoft/ox-tools/pull/162))
  - let a repository with no root toolchain file build the container image ([#161](https://github.com/microsoft/ox-tools/pull/161))

- 📚 Documentation

  - regenerate README with required tool version

- ✔️ Tasks

  - release v0.10.0

- 🧩 Miscellaneous

  - Merge remote-tracking branch 'origin/main' into u/mhavelka/update-release-0100

## [0.9.0] - 2026-09-08

- 🐛 Bug Fixes

  - retry oversized Windows coverage exports ([#166](https://github.com/microsoft/ox-tools/pull/166))
  - make anvil-fmt actually run the pinned nightly rustfmt ([#159](https://github.com/microsoft/ox-tools/pull/159))
  - address validation follow-ups ([#131](https://github.com/microsoft/ox-tools/pull/131))
  - remove Bash from ADO steps ([#160](https://github.com/microsoft/ox-tools/pull/160))

- ⚡ Performance

  - parallelize Miri test artifacts ([#123](https://github.com/microsoft/ox-tools/pull/123))

- 🏗️ Build System

  - bump cargo-coverage-gate and cargo-heather catalog pins ([#167](https://github.com/microsoft/ox-tools/pull/167))

## [0.8.0] - 2026-09-04

- ⚠️ Breaking

  - identify the ADO stage on every job wrapper invocation ([#154](https://github.com/microsoft/ox-tools/pull/154))

- ✨ Features

  - replace legacy CI with aggregate gate ([#158](https://github.com/microsoft/ox-tools/pull/158))

- 🐛 Bug Fixes

  - let the container image resolve the declared MSRV ([#155](https://github.com/microsoft/ox-tools/pull/155))

## [0.7.0] - 2026-09-03

- ✨ Features

  - emit a code-review skill for PR reviewers ([#152](https://github.com/microsoft/ox-tools/pull/152))

- 🐛 Bug Fixes

  - stop anvil-msrv-test from executing benchmarks ([#150](https://github.com/microsoft/ox-tools/pull/150))
  - adopt an unmanaged TOML table instead of duplicating it ([#140](https://github.com/microsoft/ox-tools/pull/140))
  - preserve recipe failure diagnostics ([#110](https://github.com/microsoft/ox-tools/pull/110))

## [0.6.0] - 2026-09-01

- ✨ Features

  - containerized execution - simplified ([#83](https://github.com/microsoft/ox-tools/pull/83))
  - local impact scoping via the anvil-impact recipe ([#47](https://github.com/microsoft/ox-tools/pull/47))
  - introduce cargo-gamma ([#93](https://github.com/microsoft/ox-tools/pull/93))

- ✔️ Tasks

  - update workspace dependencies and docs ([#111](https://github.com/microsoft/ox-tools/pull/111))

## [0.5.0] - 2026-08-25

- ✨ Features

  - publish scheduled failures as issues ([#65](https://github.com/microsoft/ox-tools/pull/65))
  - name dynamic failure statuses
  - report concrete GitHub failures
  - add cargo-aprz and cargo-ensure-no-default-features ([#76](https://github.com/microsoft/ox-tools/pull/76))

- 🐛 Bug Fixes

  - skip group runner tests under Miri
  - address Anvil status review feedback
  - refine GitHub check hierarchy
  - clarify aggregate check names
  - shorten failure status descriptions
  - prioritize detailed PR statuses
  - improve PR title check diagnostics ([#64](https://github.com/microsoft/ox-tools/pull/64))

- 📚 Documentation

  - design per-job status reporting

- 🏗️ Build System

  - unbreak CI by bumping the static-analysis toolchain and cargo-spellcheck ([#88](https://github.com/microsoft/ox-tools/pull/88))

- 🧩 Miscellaneous

  - Tolerate unreproducible SemVer baselines
  - Handle all Just failure diagnostics
  - Align Anvil permission documentation
  - Harden Anvil group validation output
  - Fix Anvil reusable workflow permissions
  - Merge origin/main into anvil-job-status-reporting

## [0.4.0] - 2026-08-04

- ✨ Features

  - add Docker-in-WSL container backend ([#59](https://github.com/microsoft/ox-tools/pull/59))

- ♻️ Code Refactoring

  - move container assets out of justfiles ([#63](https://github.com/microsoft/ox-tools/pull/63))

- 🐛 Bug Fixes

  - address validated CI bugs: impact scoping, failure handling, cache
    correctness, platform behavior, generated ownership markers, and tool
    catalog synchronization ([#62](https://github.com/microsoft/ox-tools/pull/62))

- 📝 Documentation

  - rename the design doc to `README.md` and update the in-code links that
    referenced its numbered sections ([#61](https://github.com/microsoft/ox-tools/pull/61))
  - add the crate logo ([#61](https://github.com/microsoft/ox-tools/pull/61))

- 🔧 Dependencies

  - bump the `toml_edit` requirement from 0.22.22 to 0.25.12 ([#44](https://github.com/microsoft/ox-tools/pull/44))
  - bump `syn` from 2.0.117 to 2.0.119 ([#57](https://github.com/microsoft/ox-tools/pull/57)) —
    lockfile only; `syn` reaches `cargo-anvil` transitively through the
    `clap_derive` and `ohno_macros` proc macros

- 📝 Notes

  - Tier recipes now route through `_anvil-run`, and a new `anvil-runner`
    managed region is emitted into the root `Justfile`. Repositories that do
    not opt into the container backend keep running natively by default, but
    regenerating does change the emitted tree.
  - Non-recipe container assets live under `.anvil/container/`; the entry
    recipe stays in `justfiles/` as a single `anvil/container.just` file.

## [0.3.0] - 2026-07-22

Reconstructed from commit history; this crate had no changelog at the time.

- ✨ Features

  - expand the GitHub backend and refresh the ADO pipeline templates ([#60](https://github.com/microsoft/ox-tools/pull/60))

- 🐛 Bug Fixes

  - run semver-checks against the pull request's target-branch baseline ([#56](https://github.com/microsoft/ox-tools/pull/56))

## [0.2.1] - 2026-07-13

Reconstructed from commit history; this crate had no changelog at the time.

- ✨ Features

  - catalog extensibility for downstream tools ([#45](https://github.com/microsoft/ox-tools/pull/45))
  - expanded check catalog, multi-region host files, and Windows/msrustup
    setup robustness ([#48](https://github.com/microsoft/ox-tools/pull/48))

- 🐛 Bug Fixes

  - correct parsing of affected packages in `anvil-loom` ([#54](https://github.com/microsoft/ox-tools/pull/54))

## [0.1.0] - 2026-06-16

Reconstructed from commit history; this crate had no changelog at the time.

- ✨ Features

  - introduce `cargo-anvil` for unified Rust build and CI scaffolding ([#33](https://github.com/microsoft/ox-tools/pull/33))
