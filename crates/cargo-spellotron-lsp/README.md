<div align="center">
 <img src="./logo.png" alt="Cargo-Spellotron-Lsp Logo" width="96">

# Cargo-Spellotron-Lsp

[![crates.io](https://img.shields.io/crates/v/cargo-spellotron-lsp.svg)](https://crates.io/crates/cargo-spellotron-lsp)
[![docs.rs](https://docs.rs/cargo-spellotron-lsp/badge.svg)](https://docs.rs/cargo-spellotron-lsp)
[![MSRV](https://img.shields.io/crates/msrv/cargo-spellotron-lsp)](https://crates.io/crates/cargo-spellotron-lsp)
[![CI](https://github.com/microsoft/ox-tools/actions/workflows/anvil-scheduled.yml/badge.svg)](https://github.com/microsoft/ox-tools/actions/workflows/anvil-scheduled.yml)
[![Coverage](https://codecov.io/gh/microsoft/ox-tools/graph/badge.svg?token=FCUG0EL5TI)](https://codecov.io/gh/microsoft/ox-tools)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](../../LICENSE)
<a href="../.."><img src="../../logo.svg" alt="This crate was developed as part of the Oxidizer project" width="20"></a>

</div>

This crate is an internal implementation detail of
[`cargo-spellotron`][__link0]. It holds the Language Server
Protocol session: open documents, protocol dispatch, diagnostics, and code actions.

Do not depend on it directly. Its API may change incompatibly without notice; it is published
only so that `cargo-spellotron` can be installed through crates.io.


<hr/>
<sub>
This crate was developed as part of <a href="../..">The Oxidizer Project</a>. Browse this crate's <a href="https://github.com/microsoft/ox-tools/tree/main/crates/cargo-spellotron-lsp">source code</a>.
</sub>

 [__link0]: https://crates.io/crates/cargo-spellotron
