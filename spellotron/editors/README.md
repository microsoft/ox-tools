# Editor extensions

`spellotron lsp` is an ordinary language server speaking over standard input and output, so most
editors need nothing but a few lines of configuration, which
[the editor guide](../../crates/cargo-spellotron/docs/EDITORS.md) has for Helix, Neovim, and Visual Studio
Code. The two
editors here are the ones where a configuration file is not what people expect: Visual Studio Code,
which has no built-in way to attach an arbitrary server, and Zed, which only starts a server that
an extension registers.

* [Visual Studio Code](#visual-studio-code)
* [Zed](#zed)
* [What they have in common](#what-they-have-in-common)

## Visual Studio Code

[`vscode/`](vscode) is a small TypeScript extension that finds the binary and starts the server. It
resolves the binary from the `spellotron.path` setting, then from the `PATH`, and says so plainly if
it finds neither rather than failing silently.

There is no build output and no `node_modules` in the repository. See
[vscode/README.md](vscode/README.md) for how to build it, run it from a development window, and
package it with `vsce`.

## Zed

[`zed/`](zed) registers `spellotron` as a language server for the languages Zed knows about that
`spellotron` can extract prose from. A Zed language server extension is a small WebAssembly module
rather than a manifest alone, because the extension is what decides where the binary comes from; in
this one that decision is to use the `lsp.spellotron.binary.path` setting if there is one and the
`PATH` otherwise, and never to download anything.

To try it before it is published, open Zed and run `zed: install dev extension`, then choose the
`spellotron/editors/zed` directory. Zed compiles it, so `wasm32-wasip2` has to be installed:

```console
$ rustup target add wasm32-wasip2
```

## What they have in common

Neither extension checks anything itself, and neither carries a word list, a dictionary, or a
setting that the command line does not also have. They start a process and pass its diagnostics to
the editor. That is deliberate: an extension that made its own decisions would be a second
implementation to keep in step with the first, and the first thing a user would notice is that the
editor and continuous integration disagreed.

Neither downloads the binary either. Installing a program from the internet the first time a file
is opened is a worse trade than a clear message naming what to install, and there are already more
ways to install `spellotron` than most people need.
