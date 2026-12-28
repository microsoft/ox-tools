<div align="center">
 <img src="./logo.png" alt="Cargo-Spellotron-Engine Logo" width="96">

# Cargo-Spellotron-Engine

[![crates.io](https://img.shields.io/crates/v/cargo-spellotron-engine.svg)](https://crates.io/crates/cargo-spellotron-engine)
[![docs.rs](https://docs.rs/cargo-spellotron-engine/badge.svg)](https://docs.rs/cargo-spellotron-engine)
[![MSRV](https://img.shields.io/crates/msrv/cargo-spellotron-engine)](https://crates.io/crates/cargo-spellotron-engine)
[![CI](https://github.com/microsoft/ox-tools/actions/workflows/anvil-scheduled.yml/badge.svg)](https://github.com/microsoft/ox-tools/actions/workflows/anvil-scheduled.yml)
[![Coverage](https://codecov.io/gh/microsoft/ox-tools/graph/badge.svg?token=FCUG0EL5TI)](https://codecov.io/gh/microsoft/ox-tools)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](../../LICENSE)
<a href="../.."><img src="../../logo.svg" alt="This crate was developed as part of the Oxidizer project" width="20"></a>

</div>

This crate is an internal implementation detail of
[`cargo-spellotron`][__link0]. It contains the word- and
document-level checking engine: dictionaries, tokenization, spelling policy, suppressions,
and suggestions.

Do not depend on it directly. Its API may change incompatibly without notice; it is published
only so that `cargo-spellotron` can be installed through crates.io.


<hr/>
<sub>
This crate was developed as part of <a href="../..">The Oxidizer Project</a>. Browse this crate's <a href="https://github.com/microsoft/ox-tools/tree/main/crates/cargo-spellotron-engine">source code</a>.
</sub>

 [__link0]: https://crates.io/crates/cargo-spellotron
