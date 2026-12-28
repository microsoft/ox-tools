<div align="center">
 <img src="./logo.png" alt="Cargo-Spellotron-Lib Logo" width="96">

# Cargo-Spellotron-Lib

[![crates.io](https://img.shields.io/crates/v/cargo-spellotron-lib.svg)](https://crates.io/crates/cargo-spellotron-lib)
[![docs.rs](https://docs.rs/cargo-spellotron-lib/badge.svg)](https://docs.rs/cargo-spellotron-lib)
[![MSRV](https://img.shields.io/crates/msrv/cargo-spellotron-lib)](https://crates.io/crates/cargo-spellotron-lib)
[![CI](https://github.com/microsoft/ox-tools/actions/workflows/anvil-scheduled.yml/badge.svg)](https://github.com/microsoft/ox-tools/actions/workflows/anvil-scheduled.yml)
[![Coverage](https://codecov.io/gh/microsoft/ox-tools/graph/badge.svg?token=FCUG0EL5TI)](https://codecov.io/gh/microsoft/ox-tools)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](../../LICENSE)
<a href="../.."><img src="../../logo.svg" alt="This crate was developed as part of the Oxidizer project" width="20"></a>

</div>

This crate is an internal implementation detail of
[`cargo-spellotron`][__link0]. It implements the `spellotron`
command, so that the tool’s behavior can be tested without spawning a process.

Do not depend on it directly. Its API may change incompatibly without notice; it is published
only so that `cargo-spellotron` can be installed through crates.io.


<hr/>
<sub>
This crate was developed as part of <a href="../..">The Oxidizer Project</a>. Browse this crate's <a href="https://github.com/microsoft/ox-tools/tree/main/crates/cargo-spellotron-lib">source code</a>.
</sub>

 [__link0]: https://crates.io/crates/cargo-spellotron
