# spellotron for Visual Studio Code

A thin client that starts `spellotron lsp` and gets out of the way. All of the checking, all of the
configuration, and all of the quick fixes come from the binary, so the editor and the command line
agree by construction and there is no second set of settings to keep in step.

* [What you get](#what-you-get)
* [Requirements](#requirements)
* [Settings](#settings)
* [Commands](#commands)
* [Building it](#building-it)
* [Publishing it](#publishing-it)
* [License](#license)

## What you get

A misspelling in a comment, a documentation comment, or a Markdown file is marked as you type. Each
suggestion is offered as a quick fix that replaces exactly the misspelled word. Two more fixes
remember it instead: `Add ... to the project word list` appends it to the project's first configured
word list, and `Add ... to my personal word list` appends it to your own list, which every project
you open reads. Both keep the list sorted.

Diagnostics are published at *information* severity. A misspelled comment should not sit in the same
list as a type error, and it should not be the reason the status bar turns red.

## Requirements

The `spellotron` binary has to be installed, and this extension will not install it for you. Any of
these will do it:

```console
$ cargo binstall cargo-spellotron
$ brew install spellotron
$ scoop install spellotron
```

or download an archive from [the releases page](https://github.com/microsoft/ox-tools/releases) and
put the binary somewhere on your `PATH`.

`spellotron` carries an en_US dictionary, so it checks as soon as it is installed. Run
`spellotron dict --paths` in a terminal to see every directory it searches and which one it settled
on; putting a larger word list in one of them gives better answers on technical prose.

## Settings

| Setting | What it does |
| --- | --- |
| `spellotron.path` | The binary to run. Empty means look on the `PATH`. |
| `spellotron.trace.server` | `off`, `messages`, or `verbose`; writes the conversation with the server to the output channel. |

`spellotron.path` exists mainly for macOS, where a graphical editor started from the dock does not
inherit the shell's `PATH` and so cannot see anything installed by `cargo` or by Homebrew. If the
extension reports that it cannot find the binary while your terminal can, that is the reason, and an
absolute path in this setting is the fix.

Everything else is configured where the rest of the project's spell checking is configured, in
`spellotron.toml`. The server resolves it per file, from the same file the command line uses. See
[the configuration reference](https://github.com/microsoft/ox-tools/blob/main/crates/cargo-spellotron/docs/CONFIG.md).

## Commands

**spellotron: Restart the language server** stops the server and starts it again. Changing either
setting does this on its own, so the command is for the case where the server has gone away and you
would rather not reload the window.

## Building it

For local builds, use the `SPELLOTRON_TOOLING_NODE` major from
[`tooling-versions.env`](tooling-versions.env) and choose a patch that meets the `engines.node`
requirement of [locked Mocha](package-lock.json#L2529-L2558). The extension host uses the editor's
embedded Node.js, not this build runtime. There is no build output in the repository, so the first
step is always to fetch the locked dependencies:

```console
$ cd spellotron/editors/vscode
$ npm ci --ignore-scripts
$ npm run compile
```

`npm run watch` rebuilds as you edit, and pressing F5 in Visual Studio Code with this directory
open launches a second window with the extension loaded.

To build an installable package:

```console
$ npm run package
```

which writes `spellotron-<version>.vsix`. Install it with **Extensions → ... → Install from VSIX**,
or with `code --install-extension spellotron-<version>.vsix`. The tooling versions file,
editor-test downloads, and scratch workspaces are excluded from the package.

The `test:integration`, `test:vsix`, and `test:glspc` npm scripts download the VS Code version
specified by `SPELLOTRON_TEST_EDITOR` in [`tooling-versions.env`](tooling-versions.env).
Set `SPELLOTRON_BIN` to the checker build to test. `VSCODE_VERSION` overrides the downloaded
editor; choose one whose embedded Node.js supports locked Mocha.

## Publishing it

Publishing needs a Visual Studio Marketplace publisher and a personal access token, and Open VSX
needs its own account and token. Neither is something the build can do on its own; see
[spellotron/DISTRIBUTION.md](https://github.com/microsoft/ox-tools/blob/main/spellotron/DISTRIBUTION.md) for what
a maintainer has to do by hand.

## License

MIT. See [LICENSE](LICENSE).
