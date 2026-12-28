# Spellotron integrations

Spellotron is maintained as part of the Oxidizer Tools workspace. Its Rust crates live
under `crates/cargo-spellotron*`; this directory contains editor adapters, distribution
wrappers, and their CI helpers.

- [User guide](../crates/cargo-spellotron/docs/guide.md)
- [Architecture](../crates/cargo-spellotron/docs/design/README.md)
- [Editor setup](../crates/cargo-spellotron/docs/EDITORS.md)
- [Distribution](DISTRIBUTION.md)

The import preserves the code, tests, fixtures, benchmarks, documentation, and ancillary
integrations from `geeknoid/cargo-spellotron` at
`b2d8dcaeee88e1883867a196da20ad024fd42453`. The original [MIT license](LICENSE),
packaged license copies, and bundled-data license notices are retained.

Rust validation uses this repository's generated Anvil recipes, and releases use
`cargo-spellotron-v<version>` tags and this repository's existing crates.io release automation.

The editor extensions, distribution wrappers, and their CI are dormant: they are kept here but
not run or published. [DISTRIBUTION.md](DISTRIBUTION.md) describes each one and how to activate it.
