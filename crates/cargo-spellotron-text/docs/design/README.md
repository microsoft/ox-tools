# Text primitives

This crate provides the shared byte-span and bounded text-distance vocabulary used by
Spellotron's extractors, checker, and language server. It has no filesystem, terminal,
configuration, or protocol responsibilities. Like the other Spellotron library crates, it is an internal implementation detail of
`cargo-spellotron`, not a supported library; its API changes without notice.

Spans identify half-open byte ranges in the original UTF-8 input. Consumers must validate
bounds and character boundaries before slicing. Distance calculations are bounded so
suggestion generation need not explore arbitrarily distant candidates. Optional `serde`
support serializes the shared values without adding application policy.

The crate is pure Rust and must compile for `wasm32-unknown-unknown`, musl, and ARM Linux
without C, build scripts, or generated grammars. Unit and integration tests cover spans,
Unicode boundaries, distance bounds, and serialization. The
[application design](../../../cargo-spellotron/docs/design/README.md) describes its consumers.
