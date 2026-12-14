# `spellotron`

A fast spell checker for source code and prose, with automatic fixes and a language server.

[![Crate](https://img.shields.io/crates/v/cargo-spellotron.svg)](https://crates.io/crates/cargo-spellotron)

* [Why `spellotron`?](#why-spellotron)
  * [Nothing else to install](#nothing-else-to-install)
  * [Quiet by default](#quiet-by-default)
  * [Safe to point at anything](#safe-to-point-at-anything)
* [Installing](#installing)
  * [Dictionaries](#dictionaries)
* [Getting started](#getting-started)
  * [A first run](#a-first-run)
  * [Choose a workflow](#choose-a-workflow)
  * [Command map](#command-map)
  * [Inspect before enforcing](#inspect-before-enforcing)
  * [Check a branch or pull request](#check-a-branch-or-pull-request)
  * [Fix safely](#fix-safely)
  * [Adopt incrementally with a baseline](#adopt-incrementally-with-a-baseline)
  * [Two opinions, not one](#two-opinions-not-one)
* [What gets checked](#what-gets-checked)
  * [Syntaxes](#syntaxes)
  * [Scope](#scope)
  * [Links in Markdown](#links-in-markdown)
  * [What is deliberately not checked](#what-is-deliberately-not-checked)
* [Teaching it your words](#teaching-it-your-words)
  * [Word lists](#word-lists)
  * [Domain vocabularies](#domain-vocabularies)
  * [Downloadable vocabularies](#downloadable-vocabularies)
  * [Words in configuration](#words-in-configuration)
  * [Frequent misspellings](#frequent-misspellings)
  * [Two spellings of one word](#two-spellings-of-one-word)
* [Configuration](#configuration)
  * [Where the file lives](#where-the-file-lives)
  * [Precedence](#precedence)
  * [Per-path overrides](#per-path-overrides)
  * [Structured data views](#structured-data-views)
  * [Explaining a setting](#explaining-a-setting)
* [Performance and caching](#performance-and-caching)
* [Editor support](#editor-support)
* [Continuous integration](#continuous-integration)
  * [A GitHub Actions workflow](#a-github-actions-workflow)
  * [A `commit-msg` hook](#a-commit-msg-hook)
  * [Exit codes](#exit-codes)
  * [JSON output](#json-output)
* [Crates](#crates)
* [Documentation](#documentation)
* [License](#license)

## Why `spellotron`?

A spell checker for code lives or dies on two things: whether it can be installed, and whether it
can be made quiet. Most of them fail the first, and the ones that pass make you pay for the second
with a configuration file you cannot reason about.

### Nothing else to install

`cargo install` is the whole installation. Spellotron does not need Hunspell, `libclang`, or any
other system library, and an American English dictionary is built in. It also builds and runs the
same way on Linux, macOS, and Windows, so the result on a developer's machine is the result in CI.

### Quiet by default

Most of the work in a code spell checker is knowing what not to report. Spellotron skips code in
backticks, URLs, paths, acronyms, and short identifier fragments; splits names like `getUserId`
into the words they are made of; and checks only comments, documentation, and prose until you ask
for more. [What is deliberately not checked](#what-is-deliberately-not-checked) lists the rules.

### Safe to point at anything

Spellotron is written entirely in safe Rust. A hostile file in a pull request can at worst produce
a wrong or annoying finding; it cannot turn the spell checker into a memory-safety problem.

## Installing

Every installation provides two commands that behave identically: `spellotron` runs standalone,
while `cargo-spellotron` lets Cargo dispatch `cargo spellotron`. The standalone command does not
need `cargo` to be present.

```console
$ cargo install cargo-spellotron --locked
```

This compiles the tool from source. Besides a Rust toolchain, the build needs a C compiler, which
most systems already have.

### Dictionaries

American English works out of the box: an `en_US` dictionary is built into spellotron and used by
default, so there is nothing to install or download, and every machine reaches the same verdict.

For another language, or to add a larger English dictionary, use Hunspell `.aff` and `.dic` files.
Dictionaries are data files, not libraries, so nothing is compiled. Either put them in a directory
and name it in the configuration file:

```toml
[dictionary]
language = "de_DE"
search-paths = ["dictionaries"]
```

or let spellotron find dictionaries installed on the system:

```console
$ sudo apt-get install hunspell-de-de          # Debian, Ubuntu
$ spellotron check --use-system-dictionaries --language de_DE
```

`use-system-dictionaries = true` under `[dictionary]` makes that permanent. It is off by default so
that a run does not depend on what a machine happens to have installed. When several dictionaries
are loaded, a word any of them knows is accepted; set `use-builtin-english-dictionary = false` to
check only against the dictionaries you name. To see which dictionaries are in use and where
spellotron looked:

```console
$ spellotron dict --paths
```

Checking a dictionary into the repository, rather than relying on system dictionaries, is what
keeps a run reproducible: a checker whose dictionary depends on what the host has installed will
pass on one machine and fail on another.

The built-in `en_US` dictionary is SCOWL 2020.12.07, generated at size 60. The collective work is
Copyright 2000-2018 Kevin Atkinson and is redistributed under SCOWL's permissive notice license;
its Ispell-derived affix data is Copyright 1993 Geoff Kuenning and uses a BSD-style license.
Spellotron is not the author of this dictionary. The complete copyright, source, credit, and
license notices are in
[`crates/cargo-spellotron-lib/dictionaries/en_US/LICENSE.txt`](../../cargo-spellotron-lib/dictionaries/en_US/LICENSE.txt)
and must remain with redistributed copies.

## Getting started

### A first run

```console
$ spellotron check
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

A `typo` is a known misspelling. When it has exactly one correction, `spellotron fix` can apply it
for you; a typo with several possible corrections is left for a person to choose. A `spelling`
finding is a word no dictionary knows, offered with suggestions for a person to choose from.

`spellotron check` with no arguments checks the whole project — the directory holding the
`spellotron.toml` that applies, or the current directory when there is none — wherever in it the
tool is run from. Named paths are relative to the current directory. They are checked whether
or not the include and exclude globs would have selected them, so `spellotron check src/mailbox.rs`
always checks that file, and overrides and the baseline apply to them just as they would in a
whole-project run.

### Choose a workflow

The same checker supports local exploration, a strict whole-tree gate, incremental adoption,
automatic correction, editor feedback, and machine-readable integrations. These are different
usage models rather than separate products:

| Goal | Command or integration |
| --- | --- |
| Check the whole project | `spellotron check --no-user-config` |
| Check one file or subtree | `spellotron check README.md docs/` |
| See the selected files without checking | `spellotron check --list-files` |
| See the extracted words without checking | `spellotron check --list-words` |
| Check only changed lines | `git diff main...HEAD \| spellotron check --in-diff -` |
| Review safe corrections | `spellotron fix --diff --certain` |
| Apply unambiguous corrections | `spellotron fix --certain` |
| Decide ambiguous corrections interactively | `spellotron fix --interactive` |
| Freeze existing debt | `spellotron baseline` |
| Explain one verdict | `spellotron why WORD --path FILE` |
| Explain effective configuration | `spellotron config explain --path FILE` |
| Check a commit message | `spellotron check --commit-msg .git/COMMIT_EDITMSG` |
| Produce structured results | `spellotron check --json report.json` |
| Produce a code-scanning log | `spellotron check --sarif report.sarif` |
| Produce a CI test report | `spellotron check --junit report.xml` |
| Publish GitHub annotations | `spellotron check --github` |
| Get live editor diagnostics | `spellotron lsp` |

### Command map

| Command | Purpose | Example |
| --- | --- | --- |
| `check` | report findings | `spellotron check src docs` |
| `fix` | preview or write corrections | `spellotron fix --diff --certain` |
| `baseline` | freeze existing findings | `spellotron baseline --output debt.txt` |
| `config init` | create documented configuration | `spellotron config init` |
| `config show` | print effective settings | `spellotron config show --path src/lib.rs` |
| `config explain` | print values and contributing layer | `spellotron config explain` |
| `why` | explain one word's verdict | `spellotron why mmap --path src/lib.rs` |
| `syntaxes` | list extractable source syntaxes and file extensions | `spellotron syntaxes` |
| `dict` | show dictionaries and search paths | `spellotron dict --paths` |
| `lsp` | run the stdio language server | `spellotron lsp --directory "$PWD"` |
| `completions` | generate shell completion | `spellotron completions zsh > _spellotron` |

Global `--directory DIR` changes where discovery and configuration resolution begin,
`--config FILE` selects one explicit project configuration, and `--no-user-config` removes the
machine's personal layer. `--color auto|always|never` controls terminal styling. The complete option reference is in
[crates/cargo-spellotron/docs/CMDLINE.md](CMDLINE.md).

### Inspect before enforcing

Use the listing and explanation commands to understand the run before making it a gate:

```console
$ spellotron check --list-files
$ spellotron check --list-words --scope comment | grep -i tokenizer
$ spellotron config show --path crates/parser/src/lib.rs
$ spellotron config explain --path crates/parser/src/lib.rs
$ spellotron why tokneizer --path crates/parser/src/lib.rs
```

`--list-files` catches discovery mistakes. `--list-words` answers whether text was extracted and
tokenized. `config explain` identifies the layer that supplied each setting, and `why` identifies
the first rule that accepted or rejected one word.

### Check a branch or pull request

```console
$ git diff origin/main...HEAD | spellotron check --in-diff -
```

`--in-diff` also accepts a patch file. Only added or replacement lines are checked; deleted lines
have no location in the current file. A filename finding is file-level, so it is checked whenever
the patch selects any current line in that file. File and standard-input patches are limited to
256 MiB. Spellotron reads and strictly validates the diff but never invokes Git itself.

### Fix safely

Preview only corrections whose answer came from a known-misspelling corpus, a capitalization rule,
or a configured policy replacement:

```console
$ spellotron fix --diff --certain
$ spellotron fix --diff --certain | git apply
```

Apply those corrections directly:

```console
$ spellotron fix --certain
```

For findings with several plausible answers, ask:

```console
$ spellotron fix --interactive
```

Without `--certain`, `fix` also corrects a word that has exactly one suggestion; a word with
several is a question for a person, and `--interactive` asks it. `--dry-run` lists what would
change without writing anything:

```console
$ spellotron fix --dry-run
would fix: src/mailbox.rs: `recieve` -> `receive`
summary: would fix 1 misspelling, left 2 misspellings
```

Every edit is verified against the file before anything is written, so a file either comes out
exactly as described or exactly as it was. See [CMDLINE.md](CMDLINE.md#spellotron-fix) for every
option.

### Adopt incrementally with a baseline

An existing project gets a wall of findings on its first run, and the usual choices are to fix
them all before the first green build or to leave the check turned off. `spellotron baseline` is the
third one:

```console
$ spellotron baseline
wrote spellotron-baseline.txt with 1043 findings

$ git add spellotron-baseline.txt
$ spellotron check
$ echo $?
0
```

Commit the file. A pull request that introduces a misspelling now fails; one that merely inherits an
old one does not. Entries are keyed by the text of the line rather than its number, so moving code
around does not resurrect a finding and editing the line does -- which is the right moment to ask,
because it is when somebody is looking at it. A run that no longer produces a frozen finding says
so; re-run `spellotron baseline` after cleanup so the file shrinks as the project improves.

### Two opinions, not one

A dictionary can tell you `recieve` is not a word and guess at what it should be. It cannot tell
you it *is* `receive`, because it has no record of anyone typing it. So spellotron also ships a
corpus of around 95,000 known misspellings, each with the word it stands for.

The corpus is asked only about a word the dictionary has already rejected, which means it can never
create a finding — only improve the answer to one. A word it knows is reported as a typo with the
correction somebody checked, rather than with the nearest words a search could find, and that is
the difference between a correction a person should review and one a hook may write unattended.

Tools that use a corpus alone never have a false positive and never catch a novel typo; tools that
use a dictionary alone catch everything and can only guess. Using both costs about 5 ms, and a run
that finds something is *faster* for it, because an answer from the corpus skips the search
entirely.

## What gets checked

### Syntaxes

`spellotron syntaxes` lists them. At present: C, C++, C#, CSS, Dart, Dockerfile, Elixir, Go,
GraphQL, Haskell, HTML, Java, JavaScript, JSON, Kotlin, Lua, Makefile, Markdown, Nix, Perl, PHP,
Protocol Buffers, Python, R, Ruby, Rust, Scala, shell, SQL, Swift, TOML, TypeScript, Vim script,
SCSS, XML, YAML, Zig, and plain text.

A file whose language is not recognized is skipped rather than checked as prose, because a binary
or a lock file has nothing in it a dictionary should be asked about. Recognized extensionless names
include `Dockerfile`, `Containerfile`, `Makefile`, `GNUmakefile`, `Justfile`, `.gitignore`,
`.dockerignore`, and `.gitattributes`, because they carry prose even though no extension identifies
their language.

### Scope

Five kinds of text can be checked, and three of them are on by default:

| Segment | Default | What it is |
| --- | --- | --- |
| `comment` | on | an ordinary comment |
| `doc-comment` | on | a documentation comment, and Python's docstrings |
| `string` | off | the contents of a string literal |
| `prose` | on | a file that is prose throughout, such as Markdown |
| `identifier` | off | the name at a declaration, not every use of it |

String literals are off because most of them are not prose: they are keys, format specifiers, and
SQL. Identifiers are off because deliberate abbreviations need a settled project word list before
the signal is useful. If either is part of the text your project wants checked, turn it on.

```toml
[options]
scope = ["comment", "doc-comment", "string", "prose", "identifier", "filename"]
```

### Links in Markdown

A Markdown file is more than prose to check for spelling, so its relative links are resolved
against the tree at the same time:

```text
anchor: `docs/CONFIG.md#word-list` is a link to an anchor that file does not have
   --> docs/README.md:31:29
    |
 31 | See [word lists](../../../docs/CONFIG.md#word-list) for the rest.
    |                  ^^^^^^^^^^^^^^^^^^^^^^^^ did you mean: #word-lists
```

Does the file exist, relative to the document linking to it, and does the anchor exist inside that
file — headings slugged the way GitHub slugs them, plus any explicit `<a id="…">`. Both questions
are answered from the repository alone: absolute URLs are ignored entirely, nothing is fetched, and
the answer does not depend on the network, the time of day, or a rate limit. Live URL checking is a
different job and belongs to a tool built for it, such as
[lychee](https://github.com/lycheeverse/lychee).

Turn it off with `--no-markdown-links`, or `markdown-links = false` under `[options]`.

### What is deliberately not checked

Most of the work in a code spell checker is refusing to report things, and the rules are worth
knowing because they are what you would otherwise be configuring around:

* **Text between backticks.** `` `serde_json` `` in a comment is a name, and the person who typed
  the backticks already said so. The same rule covers fenced code blocks, including the ones inside
  `///` documentation examples.
* **Markdown markup.** HTML tags, attributes and all, are markup, just as they are in an HTML file;
  the text between two tags is still prose. A link's target and title, and a whole link reference
  definition — `[label]: target "title"` — are skipped too, while a link's text and a footnote's are
  checked. Spellotron recognizes a tag or definition only when it ends on the line it starts on.
  It recognizes a definition only where a new block may start: after a blank line, a heading, a
  one-line HTML comment, or a thematic break (a horizontal rule such as `***`), but not in the
  middle of a paragraph. It reads `\<` as an escaped angle bracket rather than a tag.
* **Identifiers are split, then checked.** `getUserId` is checked as `get`, `User`, and `Id`, so a
  misspelled name is caught rather than skipped — and a misspelled name is the one that survives
  review, because it gets copied instead of corrected.
* **Dotted names.** `build.rs` and `checker.check` are not words, and no suggestion offered for
  them could be applied.
* **URLs, paths, and email addresses.** Any run of characters containing `://`, `@`, or a path
  separator.
* **Acronyms and words containing digits.** `HTTP` is not a misspelling of anything, and neither
  is `utf8`.
* **Words shorter than `min-length`**, three by default. Fragments that short come from splitting
  identifiers far more often than from prose.
* **Possessives**, when the stem is known. A word list entry of `spellotron` accepts `spellotron's`.

## Teaching it your words

### Word lists

A word list is a text file with one word per line. Blank lines are ignored and `#` starts a
comment.

```toml
[vocabulary]
word-files = ["words.txt"]
```

Casing follows one rule: **a lowercase entry matches any casing, and an entry containing a capital
must match exactly.** So `serde` accepts `Serde` and `SERDE`, while `MacOS` accepts only `MacOS`.
That is what lets a list assert a spelling — `GitHub`, not `Github` — without turning every entry
into a case-sensitivity decision.

From an editor, the "Add to word list" quick fix appends to the first list you configured and keeps
it sorted.

### Domain vocabularies

Spellotron ships focused vocabularies for common technical domains:

```toml
[vocabulary]
domain-vocabularies = ["code", "rust"]
```

The available names are `code`, `csharp`, `go`, `javascript`, `ops`, `python`, `rust`, `typescript`,
and `web`. They contain terms that would otherwise be repeated in project word lists, while keeping
unrelated jargon out.

### Downloadable vocabularies

Larger independently maintained lists are available through a pinned catalog:

```console
$ spellotron vocab list
$ spellotron vocab install rust-crates
```

An install downloads plain text from the exact upstream revision in the catalog, verifies its size
and SHA-256, validates Spellotron's one-entry-per-line format, and writes
`vocabularies/rust-crates.words` plus `spellotron-vocabularies.lock`. It does not run a package
manager, execute package code, or interpret CSpell configuration. Add the installed path explicitly:

```toml
[vocabulary]
word-files = ["vocabularies/rust-crates.words"]
```

Commit the word list and lock to make the vocabulary reproducible. `--offline` verifies an existing
install without network access, `--to DIR` changes the destination, and `--user` installs beside
the user configuration and prints the absolute `word-files` entry needed to activate it.

### Words in configuration

For the handful that do not justify a file:

```toml
[vocabulary]
words = ["mmap", "epoll"]
```

`vocabulary.domain-vocabularies`, `vocabulary.word-files`, and `vocabulary.words` accumulate
across configuration layers rather than replacing, so your own words and the project's are both in
force.

Known misspellings and policy replacements can also stay inline when they do not justify separate
CSV files:

```toml
[vocabulary]
corrections = { recieve = "receive", aache = ["ache", "cache"] }
replacements = { whitelist = "allowlist" }
```

### Frequent misspellings

When the same spelling or known typo is reported more than twice, the text report ends with a table
that makes repeated cleanup work easy to spot:

```console
$ spellotron check
...
Frequent Misspellings

Word      | Occurrences | First file
----------+-------------+--------------
`recieve` |           4 | src/client.rs
```

Only `spelling` and `typo` findings are tallied. Replacements, capitalization findings, variants,
and broken links do not appear in the table, and structured output remains unchanged.

### Two spellings of one word

Both spellings being words is exactly why nobody notices the split: nothing is misspelled, so
nothing is reported, and six months later searching for `normalize` finds half the occurrences.
`--report-english-variants` reports it, and the evidence is your own text.

```console
$ spellotron check --report-english-variants
variant: `catalogue` is one of two spellings this project uses, and the one it uses less
 --> docs/registry.md:12:9
  |
12 | The full catalogue is rebuilt nightly.
  |          ^^^^^^^^^ the project writes `catalog` 37 times, first at src/lib.rs:4
```

The option performs the whole-tree count needed to decide which spelling won. Use a policy
replacement when the project requires one spelling regardless of those counts. A pair is only
reported when the checker accepts both spellings, so the rules that find pairs can afford to be loose. See
[`report-english-variants`](CONFIG.md#report-english-variants).

## Configuration

```console
$ spellotron config init
```

writes a `spellotron.toml` documenting every setting at its default value, so that uncommenting a
line changes nothing until you change its value.

### Where the file lives

`spellotron` walks up from the working directory looking for `spellotron.toml`, so it behaves the
same from anywhere in a project. The walk stops at the repository root (the nearest directory
containing `.git`). Outside a Git repository, it continues to the file-system root.
An error inspecting a `.git` marker stops discovery and is reported.
Your own configuration lives in the platform's usual place;
`spellotron config explain` reports the path.

### Precedence

Lowest to highest:

1. built-in defaults
2. your own configuration, and your personal word list
3. `[workspace.metadata.spellotron]` and `[package.metadata.spellotron]` in Cargo manifests
4. the project's `spellotron.toml`
5. an `[[overrides]]` block whose `paths` match the file being checked
6. command line arguments

`--config FILE` uses that file instead of searching, and makes its directory the one relative paths
resolve against. `--no-user-config` drops layer 2, which is what CI should do so that a run does not
depend on whose machine it is on.

### Per-path overrides

```toml
[[overrides]]
paths = ["tests/**", "benches/**"]
options.scope = ["doc-comment"]

[[overrides]]
paths = ["docs/**/*.md"]
options.min-length = 2
```

### Structured data views

A view teaches the tool where the prose lives inside a JSON, YAML, TOML, or XML file, so that a
`description` is checked as prose and an `operationId` as an identifier while keys, URLs, and enums
are left alone. Selected values keep their exact byte spans, so `spellotron fix` rewrites only the
misspelled word and never the structure around it, and a file a view cannot parse is a reported
failure rather than a silent clean pass.

```toml
[[views]]
paths  = ["**/openapi.yaml"]
format = "yaml"                       # inferred for json/yaml/toml; required for xml
  [[views.select]]
  path     = "paths.*.*.description"  # prose | string | identifier | doc-comment
  kind     = "prose"
  markdown = true
  [[views.select]]
  path = "paths.*.*.operationId"
  kind = "identifier"
```

See [CONFIG.md](CONFIG.md#views) for the selector grammars.

### Explaining a setting

The question a configuration format has to answer is not "what is set" but "why is this the value".

```console
$ spellotron config explain
dictionary.language          = "en_US"  (built-in default)
vocabulary.word-files        = ["words.txt"]  (project configuration (/src/app/spellotron.toml))
options.min-length           = 3  (built-in default)
options.scope                = ["comment", "doc-comment", "prose"]  (built-in default)
...

layers, lowest precedence first:
  built-in defaults
  project configuration (/src/app/spellotron.toml)
  command line
```

`spellotron config show` prints the same values without the provenance, and
`spellotron config show --path FILE` resolves them as they would be for one particular file, with
its overrides applied.

## Performance and caching

Checking runs in parallel, and findings are always reported in the same order. By default
spellotron uses one worker thread per core, up to 16; `--jobs N` accepts 1 through 64:

```console
$ spellotron check --jobs 1     # useful while reproducing a failure
$ spellotron check --jobs 8
```

Results for unchanged files are cached in a `spellotron` directory under your platform's cache
directory, so repeated runs over the same project are much faster. The cache is safe to leave on:
any change that could alter a result -- the file, the configuration, a dictionary, a word list, or
the spellotron executable itself -- makes spellotron check the file again. The cache stays under 64 MiB, a damaged cache produces a
warning and a normal check rather than a clean result, and you can delete the directory at any time.

A single file larger than 256 MiB is refused. Exclude large machine-generated files rather than
checking them as prose. A file that grows while spellotron is checking it is reported as a failure
rather than read past the memory set aside for it; check it again once nothing is writing to it.

## Editor support

```console
$ spellotron lsp
```

speaks the Language Server Protocol over standard input and output. It publishes a diagnostic per
misspelling, offers each suggestion as a quick fix that replaces exactly the misspelled word, and
offers separate actions to add the word to the project's first configured word list or to the
user's personal word list.

Each file is checked with exactly the configuration the command line would use for it, so the
editor and CI agree. The editor checks spelling only: Markdown links, and findings that need the
whole repository such as `--report-english-variants`, are reported by `spellotron check`.

When the editor reports that `spellotron.toml` changed, the server reloads it and refreshes the
diagnostics of every open file. If the new file has an error, the editor shows a message and the
previous settings stay in effect. Changes to Cargo metadata, dictionaries, correction files, or
word lists take effect when the server restarts, as do changes to `spellotron.toml` in an editor
that does not report them.

Neovim, using the built-in client:

```lua
vim.lsp.start({
  name = 'spellotron',
  cmd = { 'spellotron', 'lsp' },
  root_dir = vim.fs.dirname(vim.fs.find({ 'spellotron.toml', '.git' }, { upward = true })[1]),
})
```

Helix and Neovim can launch it as an ordinary stdio language server. VS Code needs a generic LSP
client extension, or can run a batch task without live diagnostics or quick fixes.
[Setting up an editor](EDITORS.md) describes each model.

## Continuous integration

### A GitHub Actions workflow

The tool is a binary that exits non-zero when it finds something, so a CI job installs it and runs
it:

```yaml
name: spelling
on: [push, pull_request]

jobs:
  spelling:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
      - run: cargo install cargo-spellotron --locked
      - run: spellotron check --no-user-config --github
```

`--github` writes each finding as a warning annotation on the line that caused it, and
`--no-user-config` keeps the result independent of whose machine the run happens on. The built-in
dictionary means the job needs nothing else installed.

#### Judging a pull request on its own work

A repository that is not yet clean can still gate pull requests, by checking only what each one
changed:

```yaml
jobs:
  spelling:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - run: cargo install cargo-spellotron --locked
      - name: Check the lines this pull request changed
        run: |
          git diff '${{ github.event.pull_request.base.sha }}'...HEAD |
            spellotron check --no-user-config --github --in-diff -
```

`fetch-depth: 0` makes the pull request's base commit available to the step that creates the diff.
Spellotron consumes that diff as data and does not resolve revisions or run repository commands.

This and a committed baseline are complementary rather than alternatives. A baseline is a promise
about the whole tree that survives rebases and squashes; `--in-diff` is a question about one change.

#### Uploading to code scanning

Annotations live and die with the run that produced them. `--sarif` writes a SARIF 2.1.0 log
instead, and a later step hands it to GitHub code scanning, where each finding becomes an alert that
survives the run, tracks across pushes, and can be dismissed with a reason:

```yaml
jobs:
  spelling:
    runs-on: ubuntu-latest
    permissions:
      contents: read
      security-events: write
    steps:
      - uses: actions/checkout@v6
      - run: cargo install cargo-spellotron --locked
      - run: spellotron check --no-user-config --sarif spellotron.sarif
        continue-on-error: true
      - uses: github/codeql-action/upload-sarif@v4
        with:
          sarif_file: spellotron.sarif
```

The `security-events: write` permission belongs to the upload step, and only a workflow that wants
that step has to grant it. The `continue-on-error` is what lets the log be uploaded even when the
check failed, which is the case you most want the alerts for.

### A `commit-msg` hook

```sh
#!/bin/sh
# .git/hooks/commit-msg
exec spellotron check --commit-msg "$1"
```

checks the commit message itself — the one piece of prose in a repository that nothing else ever
looks at, and the piece that outlives the code it describes. Git's comment lines, the diff a verbose
commit appends, and the trailers are all left out; what is checked is the message a person wrote.

It exits 0 whatever it finds, so the commit goes through and the author sees the report. Add
`--reject` if you would rather be stopped than told.

### Exit codes

| Code | Meaning |
| --- | --- |
| 0 | no misspellings |
| 1 | misspellings were found |
| 2 | the tool could not run — no dictionary, bad configuration, unreadable file |

The difference between 1 and 2 is the one CI needs: a missing dictionary is not a spelling mistake,
and a job that reports it as one will be fixed by adding the word.

### JSON output

```console
$ spellotron check --json spellotron.json
```

Writes one versioned document describing the whole run: every file, every finding with its line,
column, byte span, reason, severity, suggestions, optional expected form and note, plus failures and
a summary including failed files. One document rather than a stream, because a consumer should be
able to parse the output with one call.

Report flags can be combined. For example,
`--console --json spellotron.json --sarif spellotron.sarif --junit spellotron.xml` produces all four
reports from one check; naming any report suppresses the default console report unless `--console`
is named explicitly. `--junit FILE` writes a JUnit XML report — one test suite per checked file, a
failed case per finding — that Jenkins, GitLab, and Azure DevOps read without a custom adapter.

## Crates

Install [`cargo-spellotron`](https://crates.io/crates/cargo-spellotron); it provides both
commands. The other `cargo-spellotron-*` crates on crates.io are internal parts of the tool,
published only so that `cargo install cargo-spellotron` works. Do not depend on them directly.

## Documentation

* [Command line](CMDLINE.md) — every subcommand and option
* [Configuration](CONFIG.md) — every setting, in detail
* [Editors](EDITORS.md) — setting up the language server in your editor
* [Changelog](../CHANGELOG.md)
* [Design](design/README.md) — for contributors: how the tool is built and why

## License

MIT. See [LICENSE](../../../LICENSE). The built-in English dictionary has its own license; see
[Dictionaries](#dictionaries).
