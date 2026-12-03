# Language Server Protocol adapter

This crate owns document state, protocol dispatch, position conversion, diagnostics, code
actions, and editor-session suppression state. An injected `Analyzer` supplies domain
analysis and configuration changes; an injected `DocumentLoader` supplies saved text.
The adapter does not depend on Spellotron's application configuration or dictionaries.
Like the other Spellotron library crates, it is an internal implementation detail of
`cargo-spellotron`, not a supported library; its API changes without notice.

Connections may use standard I/O in production or in-memory message channels in tests.
Initialization advertises supported capabilities. Open/change/save/close notifications
update diagnostics; code actions carry versioned edits so clients can reject stale
changes. File URIs are decoded into native paths, including Windows drives and network
authorities, without treating non-file schemes as local files.

The server handles one message at a time. When a full-text `didChange` is about to be
served, later changes to the same document already queued supersede it, so a burst is
analyzed once. Coalescing never reorders events: it stops at any request, at `exit`, and
at any other notification naming the same document (a save, a close, a reopen), and every
message it passes over is served afterwards in arrival order.

Code actions are computed from the server's stored buffer, never from the client's
diagnostics. A selection offers the fixes for the findings it overlaps; an empty range (a
cursor) offers them for a finding it sits inside or at either end of. The findings behind
one code-action request are reused by the next only for the identical document text and
only until any notification or command arrives, since either may change the buffer, the
analyzer's configuration, or the session's ignores. When excluding a file needs a
configuration edit and that configuration file is open in the editor, the edit is computed
against and versioned for the open buffer; an analyzer that cannot read the buffer has its
exclusion withheld rather than offered against different text.

Per-finding work does not grow with document size: position conversion counts UTF-16
units from the nearest of a set of checkpoints spaced about 1 KiB apart, and directive
suppression lookup (in `cargo-spellotron-extract`) is a binary search over per-line and
per-region scopes. Unit tests bound the bytes and scopes a lookup visits rather than
timing it.

Loader and analyzer failures remain visible to callers or clients rather than being
silently treated as clean documents. Shutdown follows the LSP shutdown/exit handshake.
The application must drop its connection before joining standard-I/O transport threads.

Protocol tests use in-memory connections and scripted analyzers/loaders. Each test queues
the client's messages, closes its side, and serves them synchronously on the test thread,
so a missing or extra reply is an immediate failure rather than a wait. The crate and
its dependencies remain pure Rust. See the
[application design](../../../cargo-spellotron/docs/design/README.md) and
[editor guide](../../../cargo-spellotron/docs/EDITORS.md).
