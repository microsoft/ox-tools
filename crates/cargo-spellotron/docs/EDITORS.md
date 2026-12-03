# Setting spellotron up in an editor

The `spellotron` binary is also a Language Server Protocol server, so your editor reports the same
findings as your build. There is nothing else to install: `spellotron lsp` reads the same
`spellotron.toml`, dictionaries, and word lists as `spellotron check`.

This page has a recipe for [Helix](#helix), two for [Visual Studio Code](#visual-studio-code), and
one for [Neovim](#neovim). At the end there is a note on
[what to do when nothing appears](#when-nothing-appears).

* [What the editor gets](#what-the-editor-gets)
* [Installing the binary](#installing-the-binary)
* [Helix](#helix)
* [Visual Studio Code](#visual-studio-code)
  * [As a task](#as-a-task)
  * [As a language server](#as-a-language-server)
* [Neovim](#neovim)
* [Any other editor](#any-other-editor)
* [When nothing appears](#when-nothing-appears)

## What the editor gets

| Feature | How it shows up |
| --- | --- |
| Diagnostics | A misspelling is marked as you type, not only when you save. |
| Quick fix: replace | One action per suggestion, titled `Replace with ...`; a suggestion that would break the code around it, such as `don't` inside a single-quoted string or a YAML value, is not offered. |
| Quick fix: ignore for the session | `Ignore ... in this file for this session`, which silences that word in this file until the server restarts, writing to no file. |
| Quick fix: accept in this file | `Accept ... in this file`, which writes a `spellotron:ignore-file` directive naming the word into the document as a comment; not offered for formats without comments, including plain `.json`. |
| Quick fix: exclude this file | `Exclude this file from spellotron`, which writes a bare `spellotron:ignore-file` directive into the document, or edits `[files] exclude` when the format has no comment for one (plain `.json` included). A configuration file open in the editor is edited as its unsaved text. |
| Quick fix: remember | `Add ... to the project word list`, which appends the word to the project's list. |
| Quick fix: remember everywhere | `Add ... to my personal word list`, which appends it to your own list, for every project. |
| Hover | Hovering a checked word explains the verdict and the configuration that decided it, the same account as `spellotron why --path`, for the configuration the server last loaded. |

Findings have *information* severity, so they are listed apart from errors and warnings and do not
turn a status bar red.

The server loads the dictionaries a workspace's configuration names, so trust a workspace's
dictionaries as you would its build scripts: a malicious dictionary can make checking stall the
server until you restart it.

## Installing the binary

The editor has to be able to find `spellotron` on its path:

```sh
cargo install cargo-spellotron --locked
```

See the [guide](guide.md#installing) for details.

Editors do not always inherit the shell's `PATH` — on macOS a GUI editor usually does not. If the
editor cannot start the server, give it an absolute path instead of the bare name; every recipe
below has a place for one.

## Helix

Add this to `~/.config/helix/languages.toml` — or to `.helix/languages.toml` inside a project, to
turn it on for that project alone:

```toml
[language-server.spellotron]
command = "spellotron"
args = ["lsp"]

[[language]]
name = "rust"
language-servers = ["rust-analyzer", "spellotron"]

[[language]]
name = "markdown"
language-servers = ["marksman", "spellotron"]
```

`language-servers` **replaces** the default list rather than adding to it, so name every server the
language already had. Leave `rust-analyzer` out of the first block and you get spelling diagnostics
but no type checking.

Then:

* `hx --health rust` lists the servers Helix will start for that language.
* `<space>a` offers the code actions on the word under the cursor.
* `<space>d` lists the diagnostics in the file.
* `:log-open` shows what Helix did with the server, which is where a wrong `command` shows up.

## Visual Studio Code

Visual Studio Code cannot attach a language server on its own, so there are two options: a task,
which needs no extension and gives diagnostics on demand, or a generic client extension, which gives
live diagnostics and quick fixes.

### As a task

Put this in `.vscode/tasks.json`:

```json
{
  "version": "2.0.0",
  "tasks": [
    {
      "label": "spellotron",
      "type": "shell",
      "command": "spellotron check",
      "problemMatcher": {
        "owner": "spellotron",
        "fileLocation": ["autoDetect", "${workspaceFolder}"],
        "severity": "info",
        "pattern": [
          {
            "regexp": "^(?:spelling|typo|capitalization|replace|forbidden|variant|link|anchor): (.*)$",
            "message": 1
          },
          {
            "regexp": "^\\s*--> (.+):(\\d+):(\\d+)$",
            "file": 1,
            "line": 2,
            "column": 3
          }
        ]
      },
      "presentation": { "reveal": "never" }
    }
  ]
}
```

Run it with **Terminal → Run Task → spellotron**, and the findings appear in the Problems panel with
working links. The two regular expressions match the two lines `spellotron check` writes for each
finding: a heading naming the kind of finding, then its location:

```text
typo: `wrold` is a known misspelling of `world`
 --> /home/you/project/src.rs:1:8
```

The first pattern lists every kind of finding, not only `spelling`. `autoDetect` handles the
absolute paths `spellotron check` prints.

A task has no quick fixes and no live updates, but it needs no extension, so it is safe to commit
to a shared repository.

### As a language server

For live diagnostics and quick fixes, install a generic Language Server Protocol client extension —
one that lets you name a command to run — and point it at `spellotron lsp`.
With the *Generic LSP Client* extension (`llllvvuu.llllvvuu-glspc`) the setting looks like this in
`settings.json`:

```json
{
  "glspc.serverCommand": "spellotron",
  "glspc.serverCommandArguments": ["lsp"],
  "glspc.languageId": "rust"
}
```

Other client extensions use different setting names, and some, including the older
`torokati44.glspc`, take a single `command` line instead. Every one needs the same three things: the
command `spellotron`, the argument `lsp`, and the language to attach to.

Most generic clients, this one included, attach to a single language, so covering both Rust and
Markdown needs two client extensions or one that accepts a list. If diagnostics look wrong, check
the extension's own output channel first.

## Neovim

Neovim's client is built in, so no plugin is required:

```lua
vim.api.nvim_create_autocmd("FileType", {
  pattern = { "rust", "markdown", "toml" },
  callback = function(args)
    vim.lsp.start({
      name = "spellotron",
      cmd = { "spellotron", "lsp" },
      root_dir = vim.fs.root(args.buf, { "spellotron.toml", "Cargo.toml", ".git" }),
    }, { bufnr = args.buf })
  end,
})
```

Files in the same project share one server process. `:checkhealth vim.lsp` shows what attached,
and `vim.lsp.buf.code_action()` offers the fixes.

## Any other editor

Nothing above is specific to an editor. A client needs three things:

* the command `spellotron lsp`, which speaks the protocol over standard input and output,
* a working directory inside the project, or `--directory <path>`, so that the configuration file
  and the word lists are found,
* the languages to attach to.

Error messages go to standard error, so look for them in your editor's log for the server.

## When nothing appears

* **The server is not running.** Every editor above has a log: `:log-open` in Helix, the output
  channel in Visual Studio Code, `:checkhealth vim.lsp` in Neovim. A missing binary shows up
  there, and the fix is an absolute path in the `command`.
* **Diagnostics appear for one file type and not another.** `spellotron syntaxes` lists the file
  types spellotron reads; a file it does not recognize gets no diagnostics rather than an error. To
  check such a file, map it to a known syntax with
  [`[files.syntax]`](CONFIG.md#syntax).
* **The command line disagrees with the editor.** They run the same checker, so this almost always
  means the two have different working directories. Run
  `spellotron check --directory <the project root>` and compare.
* **The dictionary is missing.** This happens for a language other than `en_US`, or for `en_US`
  when the built-in English dictionary is turned off. The server then reports no findings, which
  looks exactly like a clean file, and sends the editor a message naming the language and every
  directory it looked in. Some editors show that message only in the log. See
  [dictionaries](guide.md#dictionaries).
* **The configuration file is broken.** The server will not start, and says why on standard error,
  which appears in the editor's log.
