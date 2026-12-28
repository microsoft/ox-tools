# Editor client tests

The server side of every editor recipe is covered by
[`crates/cargo-spellotron-lib/src/editor_tests.rs`](../../../crates/cargo-spellotron-lib/src/editor_tests.rs),
which drives the real workspace and protocol server over an in-memory connection. What lives here
is the *client* side: real editors, given
exactly the configuration the [editor guide](../../../crates/cargo-spellotron/docs/EDITORS.md)
tells people to write, starting `spellotron lsp` and showing what it sends.

Every test finds the checker from `SPELLOTRON_BIN` (an absolute path) or `spellotron` on the `PATH`,
and finds its editor from an env var so it never touches the machine's real editors or the user's
configuration. Build the binary first:

```console
$ cargo build --release --bin spellotron
$ export SPELLOTRON_BIN="$PWD/target/release/spellotron"
```

## What each test exercises

| Test | Editor binary | Asserted through | Covers |
| --- | --- | --- | --- |
| [`neovim/run.sh`](neovim/run.sh) | `nvim` (headless, `--clean -l`) | `vim.lsp`, `vim.diagnostic`, `vim.lsp.util.apply_workspace_edit` | diagnostics, the three quick fixes, applying the replacement |
| [`helix/run.sh`](helix/run.sh) | `hx` (under a PTY) | `hx --health`, Helix's LSP transport log | server registration, diagnostics, the code-action request/response |
| `vscode` → `npm run test:integration` | real VS Code (`@vscode/test-electron`) | `vscode.languages`, `vscode.commands`, `vscode.workspace` | the extension: diagnostics, quick fixes, applying the replacement |
| `vscode` → `npm run test:vsix` | real VS Code | same suite, extension installed from a built `.vsix` | the packaged extension in a clean profile |
| `vscode` → `npm run test:glspc` | real VS Code + `llllvvuu.llllvvuu-glspc` | `vscode.languages.getDiagnostics` | the *Generic LSP Client* recipe end to end |
| `vscode` task assertion (in the integration suite) | real VS Code task runner | `vscode.tasks`, the problem-matcher engine | the `tasks.json` problem matcher |
| [`check_docs_sync.py`](check_docs_sync.py) | — | JSON equality | the `tasks.json` and Generic LSP Client blocks in the guide equal the tested fixtures |

The Neovim and Helix runners take `NVIM` / `HX` (and `HELIX_RUNTIME`) for the editor binaries. On CI
[`spellotron/ci/install-editor-tools.sh`](../../ci/install-editor-tools.sh)
downloads pinned builds and sets those variables. The VS Code runs download VS Code on first use and
need a display; CI runs them under `xvfb`.

```console
$ NVIM=/path/to/nvim  bash spellotron/editors/tests/neovim/run.sh
$ HX=/path/to/hx HELIX_RUNTIME=/path/to/runtime bash spellotron/editors/tests/helix/run.sh
$ ( cd spellotron/editors/vscode && npm ci && npm run test:integration && npm run test:vsix && npm run test:glspc )
```

## What is not automated, and why

* **Zed** has no headless mode and no way to install a development extension or open a file from a
  script, so its diagnostics cannot be driven from a terminal. What *is* checked is the artifact:
  the extension's `resolve_binary` logic is unit-tested (`cargo test` on the Zed crate), the crate
  builds the `wasm32-wasip2` cdylib Zed loads, and
  [`spellotron/ci/package-zed.py`](../../ci/package-zed.py) validates the package.
  The final step — the command palette's `zed: install dev extension` and seeing an underline — is
  the one irreducible manual step.
* **Helix** can be driven far enough to send `codeAction` and log the server's reply, but selecting
  an entry from the resulting popup and watching the buffer change is a TUI interaction the test
  does not assert. Applying a fix is covered headlessly by the Neovim and server tests instead.
