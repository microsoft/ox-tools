<div align="center">
 <img src="./logo.png" alt="Cargo-Spellotron Logo" width="96">

# Cargo-Spellotron

[![crates.io](https://img.shields.io/crates/v/cargo-spellotron.svg)](https://crates.io/crates/cargo-spellotron)
[![docs.rs](https://docs.rs/cargo-spellotron/badge.svg)](https://docs.rs/cargo-spellotron)
[![MSRV](https://img.shields.io/crates/msrv/cargo-spellotron)](https://crates.io/crates/cargo-spellotron)
[![CI](https://github.com/microsoft/ox-tools/actions/workflows/anvil-scheduled.yml/badge.svg)](https://github.com/microsoft/ox-tools/actions/workflows/anvil-scheduled.yml)
[![Coverage](https://codecov.io/gh/microsoft/ox-tools/graph/badge.svg?token=FCUG0EL5TI)](https://codecov.io/gh/microsoft/ox-tools)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](../../LICENSE)
<a href="../.."><img src="../../logo.svg" alt="This crate was developed as part of the Oxidizer project" width="20"></a>

</div>

A fast spell checker for source code, with automatic fixes and a language server.

Spellotron checks the parts of a project that people read: comments, documentation
comments, Markdown and other prose files, and, if you ask, string literals and identifiers.
It understands more than 35 languages and file formats, splits names like `getUserId` into
words, and ignores code in backticks, URLs, paths, and acronyms, so it reports misspellings
rather than noise.

```text
typo: `recieve` is a known misspelling of `receive`
  --> src/mailbox.rs:42:25
   |
42 |     /// Blocks until we recieve a message.
   |                         ^^^^^^^ write: receive

spelling: `handlr` is not in the dictionary
  --> src/mailbox.rs:57:12
   |
57 |     // The handlr runs once per message.
   |            ^^^^^^ did you mean: handler, handle
```

## Install

```console
$ cargo install cargo-spellotron --locked
```

This installs two commands that behave identically: `cargo spellotron` and the standalone
`spellotron`. An American English dictionary is built in, so there is nothing else to
install.

## Quick start

```console
$ spellotron check                  # report misspellings in the current project
$ spellotron fix --certain          # apply corrections that need no human judgment
$ spellotron fix --interactive      # choose between suggestions one at a time
$ spellotron baseline               # accept today's findings and fail only on new ones
$ spellotron config init            # write a documented spellotron.toml
```

## Highlights

* **Safe automatic fixes.** `spellotron fix` corrects known typos in place, previews
  changes as a patch with `--diff`, and never leaves a file half edited.
* **Incremental adoption.** A committed baseline, or `--in-diff` with a pull request’s
  diff, lets an existing project fail only on new misspellings.
* **Your vocabulary.** Project word lists, built-in vocabularies for common programming
  domains, and support for other languages’ Hunspell dictionaries.
* **Editor integration.** `spellotron lsp` is a language server that underlines misspellings
  as you type and offers suggestions as quick fixes, using the same configuration as CI.
* **CI-ready reports.** GitHub annotations, SARIF for code scanning, JSON, and XML test
  reports, with distinct exit codes for “found misspellings” and “could not run”.

## Learn more

* [User guide][__link0]:
  getting started, configuration, editors, and CI
* [Command-line reference][__link1]
* [Configuration reference][__link2]
* [Editor setup][__link3]


<hr/>
<sub>
This crate was developed as part of <a href="../..">The Oxidizer Project</a>. Browse this crate's <a href="https://github.com/microsoft/ox-tools/tree/main/crates/cargo-spellotron">source code</a>.
</sub>

 [__link0]: https://github.com/microsoft/ox-tools/blob/main/crates/cargo-spellotron/docs/guide.md
 [__link1]: https://github.com/microsoft/ox-tools/blob/main/crates/cargo-spellotron/docs/CMDLINE.md
 [__link2]: https://github.com/microsoft/ox-tools/blob/main/crates/cargo-spellotron/docs/CONFIG.md
 [__link3]: https://github.com/microsoft/ox-tools/blob/main/crates/cargo-spellotron/docs/EDITORS.md
