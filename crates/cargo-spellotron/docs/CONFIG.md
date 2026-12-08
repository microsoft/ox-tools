# Configuration

* [The file](#the-file)
  * [Where it lives](#where-it-lives)
  * [Creating one](#creating-one)
* [Precedence](#precedence)
  * [Which settings accumulate](#which-settings-accumulate)
  * [Relative paths](#relative-paths)
* [`[dictionary]`](#dictionary)
  * [`language`](#language)
  * [`search-paths`](#search-paths)
  * [`use-builtin-english-dictionary`](#use-builtin-english-dictionary)
  * [`use-system-dictionaries`](#use-system-dictionaries)
* [`[files]`](#files)
  * [`exclude`](#exclude)
  * [`include`](#include)
  * [`respect-gitignore`](#respect-gitignore)
  * [`syntax`](#syntax)
  * [`visit-hidden`](#visit-hidden)
* [`[options]`](#options)
  * [`markdown-links`](#markdown-links)
  * [`max-suggestions`](#max-suggestions)
  * [`min-length`](#min-length)
  * [`report-english-variants`](#report-english-variants)
  * [`scope`](#scope)
  * [`sic-suppression`](#sic-suppression)
  * [`skip-acronyms`](#skip-acronyms)
  * [`skip-patterns`](#skip-patterns)
  * [`skip-words-with-digits`](#skip-words-with-digits)
  * [`split-identifiers`](#split-identifiers)
* [`[vocabulary]`](#vocabulary)
  * [`correction-files`](#correction-files)
  * [`corrections`](#corrections)
  * [`domain-vocabularies`](#domain-vocabularies)
  * [`forbidden`](#forbidden)
  * [`forbidden-files`](#forbidden-files)
  * [`replacement-files`](#replacement-files)
  * [`replacements`](#replacements)
  * [`use-builtin-english-corrections`](#use-builtin-english-corrections)
  * [`word-files`](#word-files)
  * [`words`](#words)
* [`[[overrides]]`](#overrides)
* [`[[views]]`](#views)
  * [Selector grammars](#selector-grammars)
* [Settings in `Cargo.toml`](#settings-in-cargotoml)
* [Word list format](#word-list-format)
  * [Inheriting a model word's inflections](#inheriting-a-model-words-inflections)
  * [Your personal word list](#your-personal-word-list)
* [Corrections file format](#corrections-file-format)
* [Ignore directives](#ignore-directives)
* [Seeing what is in force](#seeing-what-is-in-force)

## The file

The file is TOML and is called `spellotron.toml`.

### Where it lives

Put the project's `spellotron.toml` at the root of the project. `spellotron` looks for it in the
working directory and then in each parent directory, so it behaves the same whether you run it from
the root or three directories down. The search stops at the root of the Git repository — the nearest
directory containing `.git` — so a file in a directory that merely contains your checkout is never
used. Settings in `Cargo.toml` manifests are found the same way, within the same limit.
Outside a Git repository, both searches continue to the file-system root. If a `.git` marker
cannot be inspected, discovery fails instead of continuing into parent directories.

Your own configuration, which applies to every project, lives here:

| Platform | Path |
| --- | --- |
| Linux | `$XDG_CONFIG_HOME/spellotron/spellotron.toml`, usually `~/.config/spellotron/spellotron.toml` |
| macOS | `~/Library/Application Support/spellotron/spellotron.toml` |
| Windows | `%APPDATA%\spellotron\spellotron.toml` |

`--config FILE` uses that file instead of searching, and makes its directory the one relative paths
resolve against.

### Creating one

```console
$ spellotron config init
```

writes a file listing every setting at the value the tool already uses, with every line commented
out. Uncommenting a line changes nothing until you change its value.

## Precedence

Lowest to highest:

1. built-in defaults
2. your own configuration, and your [personal word list](#your-personal-word-list)
3. a `spellotron` table in a `Cargo.toml` — see [Settings in `Cargo.toml`](#settings-in-cargotoml)
4. the project's `spellotron.toml`
5. an `[[overrides]]` block whose `paths` match the file being checked
6. command line arguments

`--no-user-config` drops layer 2. Pass it in CI, so that a run does not depend on whose machine it
runs on.

### Which settings accumulate

Most settings replace: the highest layer that sets one decides it. These accumulate across every
layer that sets them, so your personal words and the project's words both apply:

* `dictionary.search-paths`
* `files.syntax`
* `options.skip-patterns`
* `vocabulary.correction-files`
* `vocabulary.corrections`
* `vocabulary.domain-vocabularies`
* `vocabulary.forbidden`
* `vocabulary.forbidden-files`
* `vocabulary.replacement-files`
* `vocabulary.replacements`
* `vocabulary.word-files`
* `vocabulary.words`

The `files.syntax`, `vocabulary.corrections`, and `vocabulary.replacements` tables accumulate key by
key: a higher layer changes the entry for a key it names and leaves the rest of the table alone.

### Relative paths

A relative path in a configuration file is resolved against the directory that file is in, not
against the working directory. A project's `word-files = ["words.txt"]` therefore means the same
thing from anywhere in the tree.

## `[dictionary]`

### `language`

The dictionary or dictionaries to check against, named the way their Hunspell files are.

* Type: string, or a list of strings
* Default: `"en_US"`
* Command line: `--language`, repeatable

```toml
[dictionary]
language = "en_GB"
```

`language = "de_DE"` looks for `de_DE.aff` and `de_DE.dic`. A name may hold only ASCII letters,
digits, `_`, and `-`; anything else is refused. Only `en_US` is built in. For another language, run
`spellotron dict install de_DE` to download a cataloged one into `dictionaries/` and add that
directory to [`search-paths`](#search-paths), or point `search-paths` at Hunspell files of your own.

#### Several languages at once

A project whose comments are German and whose identifiers are English can name both:

```toml
[dictionary]
language = ["de_DE", "en_US"]
```

* **A word any of them knows is spelled correctly.** Be aware that this means a genuine English typo
  that happens to be a German word is not reported.
* **Suggestions are offered in the order the languages are written**, each language's suggestions
  kept together, duplicates dropped, up to `max-suggestions` in total. Name your main language
  first to get its suggestions first.
* **Every language named must be found.** If one is missing, the run fails even when the others
  were found, so a typo in a language name cannot silently drop a language.

On the command line, repeat the option: `--language de_DE --language en_US`. Giving it on the
command line replaces the configured list, so `--language en_US` alone means exactly that one
language.

### `search-paths`

Extra directories to search for `<language>.aff` and `<language>.dic`. They are always searched,
whatever [`use-system-dictionaries`](#use-system-dictionaries) is set to, and every matching pair
found in them is loaded, not only the first.

* Type: array of paths, accumulates
* Default: `[]`
* Command line: `--search-path` (repeatable)

```toml
[dictionary]
search-paths = ["dictionaries"]
```

A project's search paths, and the dictionary files in them, must stay inside the project: a path or
a linked `.aff` or `.dic` that leads outside it is refused.

Committing the dictionary a project is checked against makes every run reproducible, whatever the
host has installed.

For each language, dictionaries are consulted in this order: your search paths, then the built-in
dictionary when it applies and is enabled, then system dictionaries when
[`use-system-dictionaries`](#use-system-dictionaries) is on. A word any of them knows is accepted.
The same dictionary found twice is loaded once.

`spellotron dict` lists every dictionary loaded for each language, showing the built-in one as
`bundled (embedded)`. `spellotron dict --paths` lists the directories searched, and says when system
dictionaries are turned off.

### `use-builtin-english-dictionary`

Whether the English dictionary built into spellotron is used for `en_US`. With it, an unconfigured
`en_US` run gives the same result on every machine. Turn it off to check only against dictionaries
you provide.

* Type: boolean
* Default: `true`
* Command line: `--use-builtin-english-dictionary`, `--no-builtin-english-dictionary`

```toml
[dictionary]
use-builtin-english-dictionary = false
```

Give at most one of the two command-line flags; either one overrides the configuration.

### `use-system-dictionaries`

Whether spellotron also uses dictionaries installed for your user or the operating system, for every
language.

* Type: boolean
* Default: `false`
* Command line: `--use-system-dictionaries`

```toml
[dictionary]
use-system-dictionaries = true
```

When on, these directories are searched, in order:

* the per-user data directory's `spellotron/dictionaries`, where `spellotron dict install --user`
  puts dictionaries (`~/.local/share` on Linux, `~/Library/Application Support` on macOS, and
  `%APPDATA%` on Windows)
* `/usr/share/hunspell`, `/usr/share/myspell`, `/usr/share/myspell/dicts`, and
  `/usr/local/share/hunspell`
* `/Library/Spelling` and `~/Library/Spelling`

It is off by default so that a run does not depend on what a machine happens to have installed.
Turning it on adds these dictionaries to the ones already loaded rather than replacing them.

## `[files]`

Both glob lists are matched against the path a file has *relative to the project root* — the
directory holding `spellotron.toml` — so `docs/**/*.md` means the same thing wherever you run the
tool from, and matches what `[[overrides]] paths` matches.

### `exclude`

Globs that withdraw a file from checking, applied after `include`.

* Type: array of globs
* Default: `[]`
* Command line: `--exclude` (repeatable)

```toml
[files]
exclude = ["**/generated/**", "CHANGELOG.md"]
```

### `include`

Globs a file must match to be checked. Empty means every file whose syntax is recognized.

* Type: array of globs
* Default: `[]`
* Command line: `--include` (repeatable)

```toml
[files]
include = ["src/**", "docs/**/*.md"]
```

A path named on the command line is checked whether or not it matches.

### `respect-gitignore`

Whether to honor `.gitignore`, `.ignore`, and their relatives.

* Type: boolean
* Default: `true`
* Command line: `--no-ignore` to turn it off

A line in one of those files that cannot be parsed is reported as a warning naming the directory,
and the rest of that file's rules still apply. A file or directory whose name is not valid UTF-8 is
skipped, with a warning naming it.

### `syntax`

Which source syntax to use for files whose extension is missing, unknown, or misleading.

* Type: table of glob to syntax name, accumulates
* Default: empty
* Command line: none

```toml
[files.syntax]
"**/*.inc" = "C"
"**/*.tpl" = "HTML"
"**/Jenkinsfile" = "Groovy"
```

The value is a syntax name as `spellotron syntaxes` lists it, in any case. A file matched by a rule
is checked even when its extension is unknown, which is how a file with no extension gets checked.
A rule naming a syntax the tool does not know is ignored rather than failing the run;
`spellotron config explain` shows the rules in force.

### `visit-hidden`

Whether to descend into hidden directories.

* Type: boolean
* Default: `false`
* Command line: `--visit-hidden`

## `[options]`

### `markdown-links`

Whether the relative links in Markdown files are checked.

* Type: boolean
* Default: `true`
* Command line: `--no-markdown-links`

```toml
[options]
markdown-links = true
```

Each relative link must point at a file that exists, relative to the document holding the link,
and an anchor it asks for must exist inside that file. Absolute URLs are ignored, and nothing is
fetched from the network; to check external links, use a dedicated tool such as
[lychee](https://github.com/lycheeverse/lychee).

Anchors are matched the way GitHub generates them: from a heading's text, with duplicate headings
suffixed `-1`, `-2`, and so on, plus any explicit `<a id="…">` or `<a name="…">` in the document. An
anchor in a link to a file that is not Markdown is not checked. As on GitHub, a `?query` is ignored,
parentheses inside a target nest (`docs/a(1).md`), and backslash escapes (`docs/a\(1.md`) and
percent-encoding are decoded before comparing.
A link reference definition is checked only when its label is used somewhere in the document's
prose (outside code, link destinations and titles, and not as an inline link's own text). In a full
reference only the second label counts: `[Street names][STRASSE]` uses `STRASSE`, not
`Street names`. Labels match as Markdown matches them, ignoring case by Unicode case folding, so
that reference selects `[Straße]: streets.md`, and treating each run of whitespace as one space. An
unused definition renders nothing, and generators such as cargo-doc2readme store data in one. As
in Markdown, only the first definition of a label counts.

A broken link is reported at the link target, so `spellotron fix` offers to rewrite the target, and
a [`spellotron:ignore`](#ignore-directives) directive can excuse a link that must stay as it is.

### `max-suggestions`

The most suggestions to offer for one misspelling.

* Type: integer
* Default: `5`
* Command line: `--max-suggestions`

Generating suggestions is the slowest part of checking, so lowering this also speeds up a run.
`0` turns suggestions off entirely. `fix --interactive` lists at most nine.

### `min-length`

The shortest word worth checking.

* Type: integer
* Default: `3`
* Command line: `--min-length`

Very short fragments mostly come from splitting identifiers, not from prose.

### `report-english-variants`

Whether a word the project spells two different ways is reported.

* Type: boolean
* Default: `false`
* Command line: `--report-english-variants`

```toml
[options]
report-english-variants = true
```

`normalise` and `normalize`, `catalogue` and `catalog`, `centre` and `center`: both spellings are
words, so neither is a misspelling, but a project that uses both is hard to search. With this on,
the spelling the project uses less is reported, with how often the other spelling is written and
where it first appears. The project's own text decides which spelling wins, not an outside rule.

A pair is reported only when the project writes both spellings and the dictionary accepts both.
Capitalization is a separate question, so `Id` and `ID` are not a pair. To require one spelling
whatever the counts say, use [`replacements`](#replacements).

Turning this on makes each run read every file a second time to count the spellings. It requires
at least one English dictionary; enabling it without one is a configuration error.
`spellotron fix --certain` does not change variant findings.

### `scope`

Which source content and path components to check.

* Type: array of `"comment"`, `"doc-comment"`, `"string"`, `"prose"`, `"identifier"`, `"filename"`
* Default: `["comment", "doc-comment", "prose"]`
* Command line: `--scope` (repeatable, replaces rather than adds)

```toml
[options]
scope = ["doc-comment", "prose"]
```

| Scope | What is checked |
| --- | --- |
| `comment` | ordinary comments |
| `doc-comment` | documentation comments |
| `string` | string literals |
| `prose` | text files such as Markdown |
| `identifier` | the name a declaration introduces |
| `filename` | the last component of each file's path |

String literals are off by default because most of them are not prose. If yours are user-facing
text, add `"string"`.

`"identifier"` checks a name where it is declared — the `widht` in `let widht = 4`, `fn recieve()`,
`class Custmoer` — and not where it is used, so one misspelled name gives one finding, not one per
use. It is off by default because names are often abbreviated on purpose; turn it on once the
project's word list has settled.

`"filename"` checks the last component of each file's path, not the directories above it, so a
misspelled directory is not reported once per file inside it. It is off by default because file
names are often abbreviated, generated, or vendored. `spellotron fix` never renames files.

`--scope` replaces the configured set rather than adding to it, so `--scope comment` checks comments
and nothing else.

### `sic-suppression`

Whether an editorial `[sic]` suppresses the one misspelling immediately before it.

* Type: boolean
* Default: on when the first configured dictionary is English, off otherwise
* Command line: `--sic-suppression`, `--no-sic-suppression`

```toml
[options]
sic-suppression = true
```

`[sic]` marks a quotation as reproduced exactly, error included — useful in quoted diagnostics,
historical text, changelogs, and test fixtures. When this is on, a `[sic]` in any case right after a
word suppresses that word's finding. Quotes and punctuation between the word and the marker are
allowed, but another word is not, and no other finding on the line is affected. The `sic` itself is
not reported either.

The default depends on the first configured language because `[sic]` is an English convention.
Setting this option, or passing either flag, overrides the default. `[sic]` never excuses a
configured replacement or a [forbidden](#forbidden) term. A
[`spellotron:ignore`](#ignore-directives) directive works whatever this is set to.

### `skip-acronyms`

Whether to skip words written entirely in capitals, such as `HTTP`.

* Type: boolean
* Default: `true`

### `skip-patterns`

Regular expressions describing text that is not checked at all.

* Type: array of regular expressions, accumulates
* Default: `[]`
* Command line: none

```toml
[options]
skip-patterns = [
  "SPDX-[A-Za-z-]+: .*",
  "\\b[0-9a-f]{7,40}\\b",
  "@author .*",
]
```

Use a pattern for false positives that are not words — a license header, a commit hash, a base64
blob, a ticket identifier — where listing each occurrence would never end.

Patterns are matched against the whole text of each file, and any finding that overlaps a match is
dropped. The syntax is that of the Rust [`regex`](https://docs.rs/regex) crate. An invalid pattern
is reported, by name, when the configuration is read.

### `skip-words-with-digits`

Whether to skip words containing a digit, such as `utf8`, `sha256`, and `x86`.

* Type: boolean
* Default: `true`

### `split-identifiers`

Whether to break identifiers into their component words, so that `getUserId` is checked as `get`,
`User`, and `Id`.

* Type: boolean
* Default: `true`

Turn it off for text with deliberate mixed case, such as brand names like `iPhone` or `LaTeX`, where
splitting produces fragments that are not words.

## `[vocabulary]`

### `correction-files`

Files of the project's own known misspellings, in the [corrections file
format](#corrections-file-format).

* Type: array of paths, accumulates
* Default: `[]`
* Command line: `--correction-file` (repeatable)

```toml
[vocabulary]
correction-files = ["typos.csv"]
```

An entry for a typo the built-in corrections already know *replaces* the built-in correction, so a
project can both add its own typos and overrule ones it disagrees with.

### `corrections`

Known misspellings written directly in the configuration file.

* Type: table mapping a typo to one correction or an array of corrections, accumulates by key
* Default: `{}`
* Command line: none

```toml
[vocabulary]
corrections = { recieve = "receive", aache = ["ache", "cache"] }
```

These entries win over the built-in corrections and over every file in
[`correction-files`](#correction-files). When several configuration layers name the same typo, the
highest layer wins. An empty correction list, an empty correction, a typo containing whitespace, or
a control character anywhere in an entry is rejected, here and in correction files.

### `domain-vocabularies`

Technical vocabularies built into spellotron, so you do not have to list common jargon yourself.

* Type: array of names, accumulates
* Default: `[]`
* Command line: none

```toml
[vocabulary]
domain-vocabularies = ["rust", "code"]
```

| Name | What it holds |
| --- | --- |
| `code` | The vocabulary every code base writes: `enum`, `stdout`, `idempotent`, `substring` |
| `csharp` | C# and .NET: `dotnet`, `linq`, `nuget`, `roslyn` |
| `go` | Go: `goroutine`, `gofmt`, `marshal`, `waitgroup` |
| `javascript` | JavaScript: `ecmascript`, `jsdoc`, `nodejs`, `webpack` |
| `ops` | Deployment and infrastructure: `kubectl`, `sidecar`, `runbook`, `systemd` |
| `python` | Python: `asyncio`, `dataclass`, `pytest`, `pyproject` |
| `rust` | Rust and Cargo: `impl`, `deserialize`, `rustfmt`, `monomorphization` |
| `typescript` | TypeScript: `keyof`, `tsconfig`, `typeguard`, `typescript` |
| `web` | The browser and its ecosystem: `viewport`, `polyfill`, `stylesheet`, `transpile` |

Pick only the topics your project needs. A name that is not in this table is an error that lists
the available vocabularies. For larger optional lists, see `spellotron vocab` under
[`word-files`](#word-files).

An entry may be a compound or an identifier. Listing `MacOS` accepts `MacOS` without accepting
`Mac` throughout the project, and the same holds for `round-trip` and for compounds the dictionary
itself lists.

An entry with a capital also sets the expected capitalization: a word that differs from it only in
case is reported as a capitalization finding that names the entry.

### `forbidden`

Terms the project forbids outright, written directly in the configuration file.

* Type: array of terms, accumulates
* Default: `[]`
* Command line: `--forbidden` (repeatable)

```toml
[vocabulary]
forbidden = ["master", "slave"]
```

A forbidden term is reported even when it is spelled correctly. Unlike a
[replacement](#replacements), it names no substitute: use it for a sensitive, obsolete, or
ambiguous term where no single replacement is right. The finding carries no suggestion, and
unattended fixing never rewrites it; `spellotron fix --certain` changes it only when a separate
[correction](#corrections) exists for it. A lowercase entry matches the word in any casing, and an
entry containing a capital must match exactly.

These entries add to the terms in [`forbidden-files`](#forbidden-files), and accumulate across
configuration layers.

### `forbidden-files`

Files of forbidden terms, one term per line.

* Type: array of paths, accumulates
* Default: `[]`
* Command line: `--forbidden-file` (repeatable)

```toml
[vocabulary]
forbidden-files = ["forbidden.txt"]
```

```text
# terms this project will not ship
master
slave
```

Blank lines and lines beginning with `#` are ignored. Each entry must be a single word with no
spaces. The terms behave exactly like those in [`forbidden`](#forbidden).

### `replacement-files`

CSV files of words the project requires replacing, even when the dictionary accepts them. Use them to
enforce a house vocabulary — inclusive terminology, the spelling of a product name, a term renamed
— without relying on reviewers to remember it.

* Type: array of paths, accumulates
* Default: `[]`
* Command line: `--replacement-file` (repeatable)

```toml
[vocabulary]
replacement-files = ["replacements.csv"]
```

```csv
whitelist,allowlist
blacklist,denylist
behaviour,behavior
```

Each line is `word,replacement`, with exactly one non-empty replacement. Blank lines and lines
beginning with `#` are ignored. A replacement is checked before the dictionary, so it applies even
to correctly spelled words. The replacement is the finding's only suggestion, so `spellotron fix`
applies it like any other correction.

Files and entries are read in order, so a later entry for the same word wins. A lowercase key
matches the word in any casing, and a key containing a capital must match exactly. The replacement
is written exactly as given. An entry containing a control character is rejected, here and in
[`replacements`](#replacements).

### `replacements`

Policy replacements written directly in the configuration file.

* Type: table mapping a word to its replacement, accumulates by key
* Default: `{}`
* Command line: none

```toml
[vocabulary]
replacements = { whitelist = "allowlist", blacklist = "denylist" }
```

These behave like [`replacement-files`](#replacement-files) and win over them. When several
configuration layers name the same word, the highest layer wins.

### `use-builtin-english-corrections`

Whether to use the English corrections built into spellotron: around 95,000 known typos, each with
the word or words it is a misspelling of.

* Type: boolean
* Default: `true`
* Command line: `--no-builtin-english-corrections`

```toml
[vocabulary]
use-builtin-english-corrections = false
```

They are consulted only for a word the dictionary has already rejected, so they never add a
finding. What they change is the answer: a known typo is reported with its checked correction
rather than the dictionary's nearest guesses, and `spellotron fix --certain` applies it unattended.

They are used only when an English dictionary is configured. Your own
[`correction-files`](#correction-files) and [`corrections`](#corrections) apply whatever the
language.

Turn this off only if your project's vocabulary clashes with the built-in list; to overrule a single
entry, add your own [`corrections`](#corrections) instead.

#### Regional spelling

A typo is recognized whatever the region, but for a word whose spelling differs between English
locales, the correction follows the configured `language`. A British project corrects `color` to
`colour` and an American one corrects `colour` to `color`; Canadian keeps British `colour` but
American `organize`, and Australian follows British. With several English locales configured, both
spellings are accepted and neither is corrected. `spellotron why` names the locale that chose a
regional correction.

### `word-files`

Files of words to accept, in the [word list format](#word-list-format).

* Type: array of paths, accumulates
* Default: `[]`
* Command line: `--word-file` (repeatable)

```toml
[vocabulary]
word-files = ["words.txt", "words-crypto.txt"]
```

The first file listed in the project's configuration is where the editor's *Add to the project
word list* action and `spellotron fix --interactive` add words.

`spellotron vocab list` shows larger optional word lists, and `spellotron vocab install ID`
downloads and verifies one without turning it on. Add the path the command prints here. Project
installs default to `vocabularies/ID.words` and record their source in
`spellotron-vocabularies.lock`; commit both files so every checkout uses the same words.

### `words`

Words to accept, written directly in the configuration file, for the handful that do not justify a
separate word list.

* Type: array of strings, accumulates
* Default: `[]`
* Command line: `--word` (repeatable)

```toml
[vocabulary]
words = ["mmap", "epoll"]
```

## `[[overrides]]`

An override block names the files it applies to and the settings to change for them. It wins over
the file it appears in and loses to the command line.

```toml
[[overrides]]
paths = ["tests/**", "benches/**"]
options.scope = ["doc-comment"]

[[overrides]]
paths = ["docs/**/*.md"]
options.min-length = 2
options.split-identifiers = false
```

`paths` globs are matched against the file's path **relative to the directory holding the
configuration file**, so `docs/**` means the project's `docs`, whatever the checkout is called.

Blocks are applied in the order they appear, so for a file that matches both, a later block wins
over an earlier one.

An override can change `[dictionary]`, `[options]`, and `[vocabulary]` settings, but not `[files]`;
use the top-level `files.exclude` to stop checking files.

`spellotron config show --path FILE` shows the settings for one file with its overrides applied —
the reliable way to check that a block matches what you meant.

## `[[views]]`

A view tells spellotron where the prose is inside a structured data file. Without one, JSON, YAML,
TOML, and XML files have every string checked alike. A view instead selects named values, says how
to check each, and leaves the rest of the file unchecked. Use one to check an OpenAPI document's
`description` fields as prose and its `operationId` fields as identifiers, or a localization
catalog's values as strings, without findings from keys, URLs, and enumerations.

```toml
[[views]]
paths  = ["**/openapi.yaml", "api/**/*.yml"]
format = "yaml"                       # optional; inferred from the file otherwise

  [[views.select]]
  path     = "paths.*.*.description"  # a selector (see below)
  kind     = "prose"                  # prose | string | identifier | doc-comment
  markdown = true                     # optional, default false

  [[views.select]]
  path = "paths.*.*.operationId"
  kind = "identifier"

# An XML view must name its format, because its selectors use a different grammar.
[[views]]
paths  = ["**/*.resx"]
format = "xml"
  [[views.select]]
  path = "root/data/value"            # element text
  kind = "string"
  [[views.select]]
  path = "//@alt"                     # an attribute, at any depth
  kind = "prose"
```

* `paths` — globs matched against the file's path relative to the project root, as
  `[[overrides]] paths` are. A file uses the **first** `[[views]]` block whose `paths` match it.
* `format` — `json`, `yaml`, `toml`, or `xml`. Optional for JSON, YAML, and TOML, where it is
  inferred from the file; **required for XML**. Naming a format also lets
  [`files.syntax`](#syntax) route an unusual extension (`.resx`) into a view.
* `[[views.select]]` — a selector, the `kind` to check its matches as, and whether to read them as
  Markdown. `kind` is one of `prose`, `string`, `identifier`, or `doc-comment`.

Views accumulate across layers like `[[overrides]]`. Only values are selected; keys are never
checked. A selected value is checked only when its `kind` is in [`scope`](#scope), so a value tagged
`string` is checked only when `string` is in scope, as a string literal in source would be.

`markdown = true` reads a value as Markdown, skipping code spans, fenced blocks, HTML tags, link
targets, and link reference definitions. As in Markdown files, an HTML tag or a definition is
skipped only when it ends on the line it starts on, and a definition only where a new block starts.
It applies only where the value is written literally in the file; an escaped or folded value — a
JSON string containing `\n`, a YAML block scalar — is checked as plain text of its `kind` instead.

Findings point at the exact text in the original file, and `spellotron fix` rewrites only the
misspelled word, never the quotes, indentation, or tags around it. A file a view cannot parse is
reported as a failure, never treated as clean.

### Selector grammars

A selector names a path and nothing more. A malformed selector is a configuration error.

**Tree selectors** (JSON, YAML, TOML) address the map, array, and value tree:

| Syntax        | Meaning                                             |
| ------------- | --------------------------------------------------- |
| `key`         | a map member with exactly this key                  |
| `*`           | any single map key at this level                    |
| `[]`          | any array element                                   |
| `[n]`         | the array element at index `n` (0-based)            |
| `**`          | recursive descent: zero or more levels              |
| `["a.b"]`     | a quoted key literal, for keys containing `.` `*` `[` or spaces |

Steps join with `.`; the bracket forms attach without a leading dot, as in `paths.*.*.description`,
`servers[].url`, `messages[].text`, and `**.title`. A selector matches only string values; numbers,
booleans, and null are ignored.

**XML selectors** address the element tree and may end at an attribute:

| Syntax      | Meaning                                             |
| ----------- | --------------------------------------------------- |
| `a/b/c`     | the text of `<c>` inside `<b>` inside `<a>`         |
| `//c`, `**/c` | `<c>` at any depth                                |
| `*`         | any element at this level                           |
| `a/@attr`   | the value of attribute `attr` on `<a>`              |
| `//@attr`   | any `attr` attribute, anywhere                      |

Elements match by local name; a namespace prefix is ignored. A selector for an element checks only
that element's own text, so in `<p>hi <b>x</b> bye</p>` it checks `hi ` and ` bye`, not the text
of the nested `<b>`.

## Settings in `Cargo.toml`

A Rust project that needs only a few settings can put them in its manifest instead of a separate
file:

```toml
[workspace.metadata.spellotron]
vocabulary.words = ["mmap", "epoll"]
options.scope = ["comment", "doc-comment", "prose", "string"]
```

Both `[workspace.metadata.spellotron]` and `[package.metadata.spellotron]` are read. The package
table wins over the workspace one, and a manifest nearer the file being checked wins over one further
up. A `spellotron.toml` wins over all of them.

The table takes exactly the settings this page describes; an unknown key is an error, as it is in
`spellotron.toml`.

## Word list format

One word per line. Blank lines are ignored, and `#` starts a comment.

```text
# Words this project uses that a general dictionary does not know.

mmap
epoll
GitHub
MacOS
```

Casing follows one rule:

* **A lowercase entry matches the word in any casing.** `serde` accepts `serde`, `Serde`, and
  `SERDE`.
* **An entry containing a capital must match exactly.** `MacOS` accepts `MacOS` and nothing else, so
  `macos` is still reported, as a capitalization finding naming `MacOS`.

That lets a word list enforce a spelling such as `GitHub` rather than `Github`.

The possessive of an accepted word is accepted too: an entry of `spellotron` accepts `spellotron's`.

### Inheriting a model word's inflections

Instead of listing every form of a word — a product name's plural, a verb's tenses — an entry can
take the inflections of a *model word* the dictionary already knows, written `<word> > <model>`:

```text
# `frobnicate` is accepted, and so is every form the dictionary generates for `walk`:
# `frobnicates`, `frobnicating`, and the rest, but nothing the model's own rules do not make.
frobnicate > walk
```

Only the forms the dictionary produces for the model are accepted. The entry follows the same
casing rule as a plain entry, and `spellotron why` shows the line that accepted a word and the model
it came from.

A model that no configured dictionary knows, or a malformed entry, is an error when the
configuration is loaded. When several configured dictionaries know the model word, choose one with
`@<language>`:

```text
# `walk` is known by both dictionaries; take the English one's rules.
widget > walk@en_US
```

An entry without `>` is a plain word, so word lists stay portable across dictionaries.

### Your personal word list

A file called `words.txt` next to your own configuration file is read for every project, without
being named anywhere:

| Platform | Path |
| --- | --- |
| Linux | `~/.config/spellotron/words.txt` |
| macOS | `~/Library/Application Support/spellotron/words.txt` |
| Windows | `%APPDATA%\spellotron\words.txt` |

Use it for words that are yours rather than the project's — your name, a client's product, a term
you use in your own comments. The editor's *Add to my personal word list* action creates it the
first time you use it. `--no-user-config` ignores it along with the rest of your configuration, so
a CI run never depends on it.

Its words add to the project's lists rather than replacing them.

## Corrections file format

A corrections file has one known misspelling per line:

```text
# The typo, then the word or words it is a misspelling of.
recieve,receive
seperate,separate
lightbulb,light bulb
paramater,parameter,parametric
```

* Blank lines and lines starting with `#` are ignored.
* The first field is the typo; every field after it is a correction.
* A typo written in lowercase matches the word in any casing, and the correction keeps the casing
  of the word it replaces — `Recieve` becomes `Receive`. A typo containing a capital must match
  exactly.
* A correction may contain spaces, so a typo can be corrected to more than one word.
* An entry with more than one correction is still reported, but `spellotron fix` leaves it for you
  to choose.
* A line with no correction is an error, reported with the file it came from.

## Ignore directives

For a word that recurs, add it to a word list. For a word that appears once, put a directive next
to it instead: the directive is deleted along with the text, while a word-list entry would outlive
it and go on accepting the word everywhere.

A directive is the text `spellotron:ignore` anywhere in a line. It needs no comment syntax, so it
works in every file spellotron reads, including formats without comments.

| Written | Withdraws findings |
| --- | --- |
| `spellotron:ignore` | on the line it appears on |
| `spellotron:ignore-next-line` | on the following line |
| `spellotron:ignore-start` ... `spellotron:ignore-end` | between the two, inclusive |
| `spellotron:ignore-file` | in the whole file |

```rust
// The Xyzzy protocol negotiates a session key.  spellotron:ignore Xyzzy
```

Follow a directive with the words it applies to, as above, so that excusing one word does not also
excuse a real mistake beside it. With no words after it, a directive withdraws every finding in its
scope.

* **Everything to the right of the marker belongs to the directive** and is never checked. That is
  why `<!-- spellotron:ignore -->` works without the closing `-->` being read as a word to excuse.
* **Several directives may share a line**, and each is read in turn.
* **An unclosed `spellotron:ignore-start` runs to the end of the file.**
* **The marker is recognized anywhere**, inside a string literal as much as inside a comment.

An English project can also use the editorial `[sic]` convention; see
[`sic-suppression`](#sic-suppression).

## Seeing what is in force

```console
$ spellotron config show
```

prints the settings in force.

```console
$ spellotron config explain
```

prints them with the layer that decided each one, and lists the layers in force. Use it when a
setting is not doing what the file says; usually another layer sets it too.

```console
$ spellotron config show --path src/generated/parser.rs
```

shows the settings for that file, with its overrides applied.

```console
$ spellotron why mmap --path src/mmap.rs
```

explains how one word is judged in that file: which setting decided, and which file holds the entry
that did it. See [`spellotron why`](CMDLINE.md#spellotron-why).
