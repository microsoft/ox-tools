# Command line

* [Synopsis](#synopsis)
* [Global options](#global-options)
* [`spellotron check`](#spellotron-check)
  * [`[dictionary]`](#dictionary)
  * [`[files]`](#files)
  * [`[options]`](#options)
  * [`[vocabulary]`](#vocabulary)
  * [Frequent misspellings](#frequent-misspellings)
  * [How fast it runs](#how-fast-it-runs)
  * [Output](#output)
    * [Console](#console)
    * [JSON](#json)
    * [SARIF](#sarif)
    * [GitHub annotations](#github-annotations)
    * [JUnit](#junit)
  * [Seeing what would be checked](#seeing-what-would-be-checked)
  * [Checking a commit message](#checking-a-commit-message)
* [`spellotron fix`](#spellotron-fix)
  * [Fixing interactively](#fixing-interactively)
  * [What `fix` will not do](#what-fix-will-not-do)
* [`spellotron baseline`](#spellotron-baseline)
  * [Working the baseline down](#working-the-baseline-down)
* [`spellotron config`](#spellotron-config)
  * [`config init`](#config-init)
  * [`config show`](#config-show)
  * [`config explain`](#config-explain)
* [`spellotron why`](#spellotron-why)
* [`spellotron syntaxes`](#spellotron-syntaxes)
* [`spellotron dict`](#spellotron-dict)
  * [`dict list`](#spellotron-dict-list)
  * [`dict install`](#spellotron-dict-install)
* [`spellotron vocab`](#spellotron-vocab)
  * [`vocab list`](#spellotron-vocab-list)
  * [`vocab install`](#spellotron-vocab-install)
* [`spellotron lsp`](#spellotron-lsp)
* [`spellotron completions`](#spellotron-completions)
* [Exit codes](#exit-codes)
* [Environment](#environment)

## Synopsis

```console
$ spellotron [OPTIONS] <COMMAND>
```

The tool runs both as `spellotron` and as `cargo spellotron`; the two behave identically.

| Command | What it does |
| --- | --- |
| `check` | check files for misspellings |
| `fix` | correct misspellings in place |
| `baseline` | freeze today's findings so that only new ones are reported |
| `config init` | write a commented configuration file |
| `config show` | print the settings in force |
| `config explain` | print the settings and where each came from |
| `why` | explain how one word would be judged, and which setting decided |
| `syntaxes` | list the source syntaxes that can be checked |
| `dict` | show which dictionary is in use and where it was found |
| `vocab` | list and install optional vocabulary word lists |
| `lsp` | run as a language server |
| `completions` | print a shell completion script |

## Global options

These apply to every command.

| Option | Effect |
| --- | --- |
| `--config FILE` | use `FILE` instead of searching for `spellotron.toml`; relative paths in it resolve against its directory |
| `--color WHEN` | control colored output: `auto` (the default), `always`, or `never` |
| `--directory DIR` | resolve configuration as if run from `DIR` |
| `--no-user-config` | ignore your own configuration file and personal word list |
| `-h`, `--help` | print help |
| `-V`, `--version` | print the version |

Pass `--no-user-config` in CI, so that the result does not depend on whose machine runs it.

## `spellotron check`

```console
$ spellotron check [OPTIONS] [PATH]...
```

Checks files for misspellings. With no paths, it checks the whole project: the directory holding
the `spellotron.toml` that applies, or the current directory when there is none. Paths you name are
relative to the current directory, and are matched against globs, overrides, and the baseline by
their path relative to the project root, so a file is treated the same whether you name it or a
whole-project run finds it.

The options are grouped the same way as the [configuration file](CONFIG.md).

### `[dictionary]`

| Option | Effect |
| --- | --- |
| `--language LANGUAGE` | a dictionary to check against; repeatable |
| `--search-path DIR` | a directory to search for dictionaries; repeatable |
| `--use-builtin-english-dictionary` | load the built-in English dictionary (overrides configuration) |
| `--no-builtin-english-dictionary` | do not load the built-in English dictionary (overrides configuration) |
| `--use-system-dictionaries` | also use dictionaries installed for your user or the operating system |

### `[files]`

| Option | Effect |
| --- | --- |
| `--exclude GLOB` | a glob that withdraws a file from checking; repeatable |
| `--include GLOB` | a glob a file must match to be checked; repeatable |
| `--in-diff PATH` | check only lines added or changed by a unified diff of at most 256 MiB; `-` reads standard input |
| `--no-ignore` | check files that `.gitignore` and its relatives would skip |
| `--visit-hidden` | descend into hidden directories |

A path you name on the command line is checked even when the globs would not select it.

`--in-diff` limits a run to the lines one change adds or modifies. You choose how the diff is
produced; for example, Git can compare a branch with its merge base and pipe the result in:

```console
$ git diff main...HEAD | spellotron check --in-diff -
$ spellotron check --in-diff change.patch
```

Added and replacement lines are checked; deleted and context lines are not. New files are checked
when the patch includes them. Output from `git format-patch` works too, and so do file names that
Git quotes.

Use `--in-diff` alongside a [baseline](#spellotron-baseline), not instead of one: a baseline covers
the whole tree and survives rebases and squashes, while `--in-diff` asks about one change.

`--in-diff` also works with `fix` and `baseline`. `fix --in-diff` keeps corrections inside the
change. `fix --interactive --in-diff -` is refused, because standard input cannot carry both the
patch and your answers; pass the patch as a file instead.

### `[options]`

| Option | Effect |
| --- | --- |
| `--max-suggestions N` | the most suggestions to offer for one misspelling |
| `--min-length N` | the shortest word worth checking |
| `--no-markdown-links` | do not check the relative links in Markdown files |
| `--no-sic-suppression` | do not let an editorial `[sic]` suppress the word before it |
| `--report-english-variants` | report an English word the project spells two ways |
| `--scope KIND` | a source or path scope to check; repeatable |
| `--sic-suppression` | recognize an editorial `[sic]` as suppressing the word before it |

`--scope` **replaces** the configured set rather than adding to it, so `--scope comment` checks
comments and nothing else. The kinds are `comment`, `doc-comment`, `string`, `prose`, `identifier`,
and `filename`.

`--sic-suppression` and `--no-sic-suppression` override the default, which is on when the first
configured dictionary is English and off otherwise. When it is on, an editorial `[sic]` right after
a misspelling suppresses that one word. It never excuses a configured replacement or a forbidden
term. See [`sic-suppression`](CONFIG.md#sic-suppression).

`--no-markdown-links` turns off link checking in Markdown files. By default, each relative link
must point at a file that exists, and an `#anchor` must match a heading in that file the way GitHub
names it. Absolute URLs are never fetched. See [`markdown-links`](CONFIG.md#markdown-links).

`--report-english-variants` reports an English word the project spells two ways — `normalise`
beside `normalize`, `catalogue` beside `catalog`. The less common spelling is reported, with how
often the project writes the other one and where it first does. Both spellings are words, so this is
about consistency rather than misspelling. The whole tree is counted to decide which spelling wins,
which makes the run slower. It needs at least one English dictionary; enabling it without one is a
configuration error. To require one spelling whatever the counts say, use
[`replacements`](CONFIG.md#replacements). See
[`report-english-variants`](CONFIG.md#report-english-variants).

### `[vocabulary]`

| Option | Effect |
| --- | --- |
| `--correction-file FILE` | a file of the project's own known misspellings; repeatable |
| `--forbidden WORD` | a term the project forbids outright; repeatable |
| `--forbidden-file FILE` | a file of forbidden terms, one per line; repeatable |
| `--no-builtin-english-corrections` | do not use the English corrections built into spellotron |
| `--replacement-file FILE` | a file of policy replacements; repeatable |
| `--word WORD` | an extra acceptable word; repeatable |
| `--word-file FILE` | a file of extra acceptable words; repeatable |

`--correction-file`, `--forbidden-file`, `--forbidden`, `--replacement-file`, `--search-path`,
`--word-file`, and `--word` add to what the configuration files set rather than replacing it.

A forbidden term is reported even when it is spelled correctly. It has no suggestion, and unattended
fixing never rewrites it. A lowercase entry matches any casing; an entry with a capital matches
exactly. A forbidden file holds one term per line, and lines starting with `#` are comments. See
[`forbidden`](CONFIG.md#forbidden).

spellotron includes around 95,000 known English misspellings, each with its correction. They are
consulted only for a word the dictionary has already rejected, so they never add a finding; they
replace the dictionary's guesses with a known correction. `--no-builtin-english-corrections` turns
them off. `--correction-file` adds your own, and your entry wins over a built-in one for the same
typo. See [`use-builtin-english-corrections`](CONFIG.md#use-builtin-english-corrections).

### Frequent misspellings

At the end of console output, spellotron lists every misspelling or known typo reported more than
twice, with how often it occurs and the first file it appears in. Replacements, capitalization
findings, variants, and broken links are not listed. The JSON, SARIF, JUnit, and GitHub reports do
not include this summary.

### How fast it runs

| Option | Effect |
| --- | --- |
| `--jobs N` | how many files to check at once, from 0 to 64; 0, the default, uses one thread per core, up to 16 |

Findings are reported in path order whatever this is set to, so `--jobs` changes only how long a
run takes. `--jobs 1` helps when you are profiling a run or narrowing down a crash.

### Output

```console
$ spellotron check                         # console output by default
$ spellotron check --console               # console output explicitly
$ spellotron check --json report.json
$ spellotron check --sarif report.sarif
$ spellotron check --junit report.xml
$ spellotron check --github
```

You can combine the report flags, so
`--console --json report.json --sarif report.sarif --junit report.xml` produces all four from one
run. When any report flag is given, console output appears only if `--console` is given too. Two
reports may not write to the same file.

#### Console

```text
typo: `recieve` is a known misspelling of `receive`
  --> /src/app/src/mailbox.rs:42:25
   |
42 |     /// Blocks until we recieve a message from the qeueu.
   |                         ^^^^^^^ write: receive

spelling: `qeueu` is not in the dictionary
  --> /src/app/src/mailbox.rs:42:52
   |
42 |     /// Blocks until we recieve a message from the qeueu.
   |                                                    ^^^^^ did you mean: queue

summary: 2 misspellings in 1 file (checked 84)
```

Each finding starts with its kind:

| Kind | Meaning |
| --- | --- |
| `spelling` | the word is not in any configured dictionary or word list |
| `typo` | the word is a known misspelling |
| `capitalization` | the word is known, but written with the wrong capitals |
| `replace` | the project requires a different word, by a [replacement](CONFIG.md#replacements) |
| `forbidden` | the project [forbids](CONFIG.md#forbidden) the term outright |
| `variant` | the project spells this word two ways, and this is the less common one |
| `link` | a Markdown link points at a file that does not exist |
| `anchor` | a Markdown link points at an anchor that its file does not have |

When there is one right answer, it follows `write:`; otherwise the dictionary's guesses follow
`did you mean:`. For example, a word list that lists `GitHub` makes `github` a capitalization
finding:

```text
capitalization: `github` is written `GitHub`
  --> /src/app/src/mailbox.rs:12:12
   |
12 |     // the github page explains it
   |            ^^^^^^ write: GitHub
```

Color is used when the output is a terminal, and turned off when it is not, when `NO_COLOR` is set,
or when `TERM` is `dumb`.

#### JSON

The JSON report is one versioned document for the whole run, so you can parse it with a single call:

```json
{
  "version": 1,
  "summary": { "files_checked": 84, "files_with_findings": 1, "findings": 2, "files_failed": 0 },
  "files": [
    {
      "path": "/src/app/src/mailbox.rs",
      "findings": [
        {
          "word": "recieve",
          "kind": "doc-comment",
          "reason": "typo",
          "severity": "ordinary",
          "line": 42,
          "column": 25,
          "start": 1180,
          "end": 1187,
          "suggestions": ["receive"],
          "expected": "receive"
        },
        {
          "word": "qeueu",
          "kind": "doc-comment",
          "reason": "spelling",
          "severity": "ordinary",
          "line": 42,
          "column": 52,
          "start": 1207,
          "end": 1212,
          "suggestions": ["queue"]
        }
      ]
    }
  ],
  "failures": []
}
```

| Field | Meaning |
| --- | --- |
| `kind` | where the word was found: `comment`, `doc-comment`, `string`, `prose`, `identifier`, or `filename` |
| `reason` | why it was reported, one of the kinds in the [console table](#console) |
| `severity` | currently always `ordinary` |
| `line`, `column` | one-based, counting characters |
| `start`, `end` | zero-based byte offsets into the file, for editors and rewriting tools |
| `suggestions` | possible corrections, best first; empty when there are none |
| `expected` | the single right answer, for a known typo with one correction, a capitalization, or a replacement; absent otherwise |
| `note` | for a `variant`, how often the project writes the other spelling and where it first does; absent otherwise |

`failures` lists the files that could not be checked, each with a `path` and a `message`. The rest
of the report is still complete, and the run exits 2.

#### SARIF

The SARIF report is a SARIF 2.1.0 log, the format GitHub code scanning ingests:

```console
$ spellotron check --sarif spellotron.sarif
```

Upload it with `actions/upload-sarif` or the GitHub API. Each finding becomes a result under a rule
named for its kind: `spellotron/misspelling`, `spellotron/correction` (a known typo),
`spellotron/capitalization`, `spellotron/replace`, `spellotron/forbidden`, `spellotron/variant`,
`spellotron/link`, and `spellotron/anchor`. Every rule defaults to the `warning` level.

* **Paths** are relative to the project root, so the service can match them to the repository. A
  file outside the project — one you named from another checkout — keeps its absolute path as a
  `file:` URI, which GitHub ignores.
* **Moving a line does not re-alert.** Each result carries a fingerprint built from the path, the
  word, and the text of its line, not the line number, so inserting a paragraph above an existing
  finding does not raise it as new.
* **One-click fixes** are attached only to findings with exactly one suggestion, for the same reason
  [`spellotron fix`](#spellotron-fix) leaves the others alone.
* **Unreadable files** are reported as tool notifications rather than results, so they are never
  alerted on or dismissed as if they were misspellings.

#### GitHub annotations

`--github` prints one [workflow annotation](https://docs.github.com/actions/reference/workflow-commands-for-github-actions)
per finding and nothing else, so a workflow step can write it straight to the job log:

```text
::warning file=src/mailbox.rs,line=42,col=52,endColumn=57,title=spelling::`qeueu` is not in the dictionary, did you mean: queue
```

Paths are relative to the project root, and text is escaped as the annotation format requires. A
file that could not be checked is annotated as `::error` rather than `::warning`. There is no
summary line.

#### JUnit

The JUnit report is a JUnit XML document, which Jenkins, GitLab, Azure DevOps, and most CI
dashboards pick up without an adapter:

```console
$ spellotron check --junit report.xml
```

Each checked file becomes a `<testsuite>` named for its path relative to the project root. Each
finding becomes a failed `<testcase>` carrying the same message the console shows; a file with no
findings becomes a single passing case. A file that could not be checked becomes an errored case.
The exit status is the same as with any other report.

### Seeing what would be checked

| Option | Effect |
| --- | --- |
| `--list-files` | print every file that would be checked, one per line, and check nothing |
| `--list-words` | print every distinct word that would be checked, one per line, and check nothing |

Use these when you expected a finding and did not get one. `--list-files` prints paths in the
order the run would visit them, in a form you can paste back onto a command line. `--list-words`
prints each word once, sorted. If a word is missing from that list, it was never checked: its scope
is switched off, it is shorter than `options.min-length`, or the file's syntax does not expose it.

```console
$ spellotron check --list-words --scope comment | grep -i widget
```

`--list-words` ignores [ignore directives](CONFIG.md#ignore-directives), so a suppressed word still
appears.

Both options honor every file-selection and settings option, cannot be combined with each other,
and always exit 0. The listing goes to the console by default, or to a file with `--json FILE`:

```json
{ "version": 1, "words": ["brown", "fox", "quick"] }
```

`--sarif`, `--junit`, and `--github` are refused with a listing, because those formats describe
findings and a listing has none. A code scanning service given an empty report would close every
open alert.

### Checking a commit message

| Option | Effect |
| --- | --- |
| `--commit-msg FILE` | check the commit message in this file, and nothing else |
| `--reject` | with `--commit-msg`, exit non-zero when the message has findings |

```console
$ spellotron check --commit-msg .git/COMMIT_EDITMSG
```

Only the message you wrote is checked. Git's comment lines, everything below the scissors line that
`git commit --verbose` adds (including the diff), and the final block of trailers such as
`Signed-off-by` are skipped. A paragraph that merely begins with a word and a colon is still
checked.

As a `commit-msg` hook, which Git calls with the path of the message file:

```sh
#!/bin/sh
# .git/hooks/commit-msg
exec spellotron check --commit-msg "$1"
```

By default the hook exits 0 whatever it finds: the commit goes through and you see the report. Add
`--reject` once your word list has settled and you want misspelled messages stopped.

Line and column numbers match the file as you wrote it, `--json FILE` works as usual, and ignore
directives apply.

## `spellotron fix`

```console
$ spellotron fix [OPTIONS] [PATH]...
```

Checks the same files `check` does, with the same settings, and writes corrections back. Every
[`[dictionary]`](#dictionary), [`[files]`](#files), [`[options]`](#options), and
[`[vocabulary]`](#vocabulary) option works here too, including `--in-diff`. The report flags and
`--jobs` do not apply.

| Option | Effect |
| --- | --- |
| `--dry-run` | say what would be changed, and change nothing |
| `--diff` | print a unified diff of the corrections, and change nothing |
| `-i`, `--interactive` | ask about every misspelling, including those with several suggestions or none |
| `--certain` | correct only findings with one known answer, leaving the dictionary's guesses alone |

Without `--interactive`, only a misspelling with exactly one suggestion is corrected; one with
several plausible corrections is left for a person. So is a correction that would break the code
around it. Inside a string literal, or a value a [view](CONFIG.md#views) selects from YAML, JSON,
TOML, or XML, `fix` writes only ASCII letters, digits, spaces, `-`, `_`, and `.`; into an
identifier, only ASCII letters, digits, and `_`, starting with an ASCII letter, `_`, or the
misspelled word's own first character. A letter the
misspelled word already contains is always allowed, and so are its apostrophes, as long as there are
just as many and each stays between two letters. So `'dont'` in Python is reported but not turned into `'don't'`, and a correction
you type with `--interactive` is held to the same rule: when it does not fit, `fix` says so and
leaves the word for you to change by hand. Anything left uncorrected makes the command exit 1, so
`spellotron fix && git diff` tells you everything that happened.

`--certain` narrows that further, to known typos, [replacements](CONFIG.md#replacements), and
capitalization findings — answers somebody decided rather than ones the dictionary guessed. Use it
for hooks and bots that rewrite a tree nobody is watching. It cannot be combined with
`--interactive`.

```console
$ spellotron fix --dry-run
would fix: src/lib.rs: `retrun` -> `return`
summary: would fix 1 misspelling, left 2 misspellings
```

`--diff` prints the same decisions as a unified diff, ready to review, apply, or attach to a pull
request:

```console
$ spellotron fix --diff
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -40,7 +40,7 @@
 fn parse(text: &str) -> Result<Ast, Error> {
     let mut cursor = Cursor::new(text);
 
-    // Bail out early on the empty input, and retrun the root node otherwise.
+    // Bail out early on the empty input, and return the root node otherwise.
     if text.is_empty() {
         return Ok(Ast::Empty);
     }
```

Paths are relative to the project root with `a/` and `b/` prefixes, so `spellotron fix --diff | git
apply` and `spellotron fix --diff | patch -p1` both work from the project root. `--diff` implies
`--dry-run`, and giving both is fine. Standard output carries only the patch; the summary and any
unreadable-file warnings go to standard error. `--diff` cannot be combined with `--interactive`.

### Fixing interactively

`--interactive` shows each misspelling with numbered choices:

```console
$ spellotron fix --interactive
spelling: `paramter` is not in the dictionary
  --> src/lib.rs:42:9
   |
42 |     let paramter = value;
   |         ^^^^^^^^
1) Replace with 'parameter'
2) Replace with 'parameters'
S) Skip
A) Always Skip (this session)
W) Add 'paramter' to /src/app/words.txt as a Custom Word
C) Enter Correction
Q) Quit
```

Press one key to choose; you do not need Enter except after typing a correction. Letters work in
either case. At most nine suggestions are listed.

| Key | Effect |
| --- | --- |
| `1`–`9` | replace this occurrence with that suggestion |
| `S` | skip this occurrence |
| `A` | skip every remaining occurrence of this word in this run |
| `W` | add the word to the project's vocabulary, so later checks accept it |
| `C` | type your own correction |
| `Q` | stop; everything not yet decided is left alone |

Any other key asks again. If input ends, the command stops without changing anything further, so
running `fix --interactive` from a script cannot accept answers on its own.

`W` writes the word to the **first word file the project configures**, or to `vocabulary.words` in
`spellotron.toml` when no word file is configured; the menu names the destination. It never writes
to your personal configuration. The source is left as it is, and later occurrences of the word are
accepted for the rest of the run. `W` is unavailable, and says why, for a finding that is not an
ordinary misspelling (a forbidden term, a replacement, a link, or a variant), under `--dry-run`, and
when the project has no configuration file.

`C` prompts with `enter correction:`; an empty answer backs out to the menu. After you type a
correction, choose:

| Key | Effect |
| --- | --- |
| `O` | apply it to this occurrence |
| `A` | apply it to this and every later occurrence of the word in this run, without saving it |
| `C` | save it as a project correction, then apply it |
| `B` | go back to the menu |

Saving appends the mapping to the **first correction file the project configures**, or to
`vocabulary.corrections` in `spellotron.toml` when none is configured; the menu line names the typo,
correction, and destination. Comments and formatting in that file are preserved. Saving the same
mapping again does nothing, and a different correction for a typo that already has one is refused
rather than overwritten. A saved correction is applied to the rest of the run without asking, and
later `check` and `fix` runs, and the editor, treat it as a known typo. If saving fails — a
conflict, a read-only file, or a file changed by someone else — neither the correction file nor the
source is changed. Under `--dry-run`, saving is unavailable, and `O` and `A` change nothing.

### What `fix` will not do

* It honors [ignore directives](CONFIG.md#ignore-directives): a word you told spellotron to accept
  is never rewritten.
* It ignores the [baseline](#spellotron-baseline): a baseline means "do not fail the build over
  this", not "do not correct it".
* It never half-corrects a file. Every edit is checked against the file before writing, and if any
  edit in a file no longer matches, the whole file is left alone and the reason is printed.

## `spellotron baseline`

```console
$ spellotron baseline [OPTIONS] [PATH]...
```

Freezes every current finding, so that later checks report only new ones. This is how a codebase
with a thousand existing misspellings adopts the tool today instead of never:

```console
$ spellotron check
... 1043 findings ...

$ spellotron baseline
wrote /src/app/spellotron-baseline.txt with 1043 findings

$ spellotron check
$ echo $?
0
```

Commit the file. From then on, a pull request that introduces a misspelling fails, and one that
merely inherits an old one does not.

The file is plain, sorted text that diffs cleanly:

```text
# Findings this project has agreed to carry, written by `spellotron baseline`.
#
# Each line is a path, the word that was reported, a fingerprint of the line it was
# on, and which identical occurrence it was. Moving the line does not resurrect the
# finding; editing it does.
src/parser.rs recieve 3d3e1bf9 #0
src/parser.rs seperator a1c07b42 #0
```

Each entry is tied to the file, the word, and the **text of its line**, not the line number. So:

* moving code around, or editing other lines, does not bring a frozen finding back, and
* editing the line a misspelling is on does — that is when its author is looking at it.

A path that starts with `#` or `"`, starts or ends with whitespace, or contains a control character
is written as a JSON string, such as `"#notes.md" recieve 3d3e1bf9 #0`.

| Option | What it does |
| --- | --- |
| `--output FILE` | write somewhere other than `spellotron-baseline.txt` in the project root |
| `--stdout` | print the baseline instead of writing a file |
| `--jobs N` | how many files to check at once |

`baseline` also takes every [`[dictionary]`](#dictionary), [`[files]`](#files),
[`[options]`](#options), and [`[vocabulary]`](#vocabulary) option, and freezes exactly what `check`
would report with them.

The file is rewritten from scratch each time, so re-running the command is always safe. If any file
or directory could not be read or checked, `baseline` names it on standard error, writes nothing,
leaves any existing baseline unchanged, and exits with status 2: a partial result would record
unread files as clean. Make those paths readable or exclude them, then run it again.

### Working the baseline down

`check` reads `spellotron-baseline.txt` from the project root when it exists, and tells you when it
holds findings that no longer occur:

```console
$ spellotron check
note: the baseline holds 2 findings this run did not produce; `spellotron baseline` will drop them
  `recieve` in src/parser.rs
  `seperator` in src/parser.rs
```

This note never fails the run. Re-run `spellotron baseline` to drop those entries. A run limited to
some paths or to a diff names only entries in the files it checked, and entries whose file no
longer exists; it cannot tell whether the findings in files it skipped are still there.

| Option on `check` | What it does |
| --- | --- |
| `--baseline FILE` | read the baseline from somewhere else |
| `--no-baseline` | report everything, including what the baseline holds |

A file named with `--baseline` must exist, so a typo in the name is an error. Without the option, a
project that has no baseline simply reports everything.

The baseline file itself is never checked.

## `spellotron config`

### `config init`

```console
$ spellotron config init [--output FILE] [--force]
```

Writes a configuration file listing every setting at its default value, with every line commented
out. It writes `spellotron.toml` in the current directory unless you pass `--output`, and does not
overwrite an existing file without `--force`.

### `config show`

```console
$ spellotron config show [--path FILE]
```

Prints the settings in force. `--path FILE` shows them as they apply to that file, with any matching
`[[overrides]]` applied — the reliable way to confirm that an override matches what you meant.

### `config explain`

```console
$ spellotron config explain [--path FILE]
```

Like `config show`, but names the layer that decided each setting, then lists the layers in force:

```text
dictionary.language          = ["en_US"]  (built-in default)
vocabulary.word-files        = ['/src/app/words.txt']  (project configuration (/src/app/spellotron.toml))
options.min-length           = 3  (built-in default)
...

layers, lowest precedence first:
  built-in defaults
  project configuration (/src/app/spellotron.toml)
  command line
```

Use it when a setting is not doing what a file says it should. The usual answer is that a higher
layer sets it too.

## `spellotron why`

```console
$ spellotron why <WORD> [--path FILE] [OPTIONS]
```

Tells you how one word would be judged, which rule decided, and which file to edit to change it:

```console
$ spellotron why mmap
`mmap` is accepted: the project accepts it
    setting: vocabulary.word-files = ['/src/app/words.txt']  (project configuration (/src/app/spellotron.toml))
    entry: /src/app/words.txt:14

$ spellotron why recieve
`recieve` would be reported: it is a known misspelling of `receive`
    setting: vocabulary.use-builtin-english-corrections = true  (built-in default)
    entry: the corpus of known misspellings that ships with spellotron

$ spellotron why utf8
`utf8` is accepted: it contains a digit, and such words are skipped
    setting: options.skip-words-with-digits = true  (built-in default)
```

The rules are applied in the same order a check applies them, and the first one that decides is the
answer. That is why a word can be accepted for a reason that has nothing to do with the dictionary:
`HTTP` is skipped as an acronym before any dictionary is consulted.

`--path` asks about a particular file, so that a matching `[[overrides]]` block applies. A word
accepted in `docs/` and reported in `src/` gives two different answers. `why` also accepts the
`[dictionary]`, `[files]`, `[options]`, and `[vocabulary]` options of `check`.

`why` always exits 0.

## `spellotron syntaxes`

```console
$ spellotron syntaxes
```

Lists the source syntaxes spellotron can check, with the file extensions recognized for each. Look
here when a file is skipped unexpectedly; [`files.syntax`](CONFIG.md#syntax) maps other files to a
syntax.

## `spellotron dict`

```console
$ spellotron dict [--paths] [--language LANGUAGE]... [--search-path DIR]...
                  [--use-builtin-english-dictionary | --no-builtin-english-dictionary]
                  [--use-system-dictionaries]
```

Shows which dictionaries are in use for each configured language and where each came from. A word
is accepted when any of a language's dictionaries knows it. They are listed in the order they are
consulted — your search paths first, then the built-in dictionary, then dictionaries found on the
system — and the built-in one is shown as `bundled (embedded)`:

```text
language: en_US

en_US:
  - /project/dictionaries/en_US.aff + /project/dictionaries/en_US.dic [explicit]
  - bundled (embedded) [bundled]
```

The dictionary options are the same as for `check`, so `dict` previews exactly what a run would
load.

`--paths` lists the directories searched, separating your search paths from the system ones, and
says when system discovery is off:

```text
search paths, in order:
  explicit:  /project/dictionaries
  automatic: disabled (set `dictionary.use-system-dictionaries` or pass `--use-system-dictionaries`)
```

When a dictionary cannot be found, the directories searched are always printed, followed by what to
do about it, and the command exits 2, so a setup script can install one when it is missing.

### `spellotron dict list`

```console
$ spellotron dict list
```

Lists the dictionaries spellotron can install, each with its license and the upstream source it
comes from.

### `spellotron dict install`

```console
$ spellotron dict install LANGUAGE [--user] [--to DIR] [--offline]
```

Downloads a dictionary from the exact upstream revision the catalog names, checks its size and
SHA-256 checksum before writing anything, and records what it fetched in
`spellotron-dictionaries.lock`.

By default the files go into a `dictionaries` directory in the project, and the lock file next to
`spellotron.toml`. Commit both and add `search-paths = ["dictionaries"]` to the configuration, and
every checkout checks against the same dictionary. `--to DIR` chooses another project directory.
`--user` installs into your per-user data directory instead, where `--use-system-dictionaries` finds
it.

`--offline` downloads nothing: it verifies an installed dictionary against the catalog and fails if
it is missing or altered.

Only `dict install` and `vocab install` use the network; `check`, `fix`, and the language server
never download anything. Downloads use HTTPS only and are limited in size and time. A file that does
not match its catalog entry fails the install rather than being used. A downloaded dictionary keeps
its own license, which `dict list` and `dict install` show.

## `spellotron vocab`

The vocabulary catalog offers larger optional word lists, beyond the
[`domain-vocabularies`](CONFIG.md#domain-vocabularies) built into spellotron. Each is a plain word
list, one entry per line.

### `spellotron vocab list`

```console
$ spellotron vocab list
```

Lists each installable vocabulary with its description, license, source repository, and pinned
upstream revision.

### `spellotron vocab install`

```console
$ spellotron vocab install ID [--user] [--to DIR] [--offline]
```

Downloads the list, checks its size and SHA-256 checksum, checks that it is a valid UTF-8 word list,
and only then writes it. By default it goes to `vocabularies/ID.words` in the project, and its
source is recorded in `spellotron-vocabularies.lock`.

Installing does not turn the list on. The command prints the path to add to
[`word-files`](CONFIG.md#word-files) under `[vocabulary]`. Commit the word list and the lock file so
every checkout uses the same words. `--to DIR` chooses another project directory. `--user` installs
next to your own configuration and prints the absolute path to add to it.

`--offline` downloads nothing: it verifies the installed file against the catalog and fails if it
is missing or changed. Network use follows the same rules as [`dict install`](#spellotron-dict-install).

## `spellotron lsp`

```console
$ spellotron lsp
```

Runs as a Language Server Protocol server over standard input and output, for editors. It takes no
paths; the editor says which files to check. [Setting up an editor](EDITORS.md) has the
configuration for each editor.

Diagnostics are published when a file is opened, changed, and saved. Each finding offers these
quick fixes, in order:

1. **Replace with** each suggestion.
2. **Ignore in this file for this session** silences the word in that file. It writes no file and
   is forgotten when the server exits.
3. **Accept in this file** writes a `spellotron:ignore-file` directive naming the word into the
   document, as a comment in the file's language, so the word is accepted throughout that file and
   nowhere else. You see the edit before it is applied. It is not offered for a file whose format
   has no comment to hold a directive, which includes plain `.json`: a comment would make it
   invalid for strict JSON readers, so only `.jsonc` gets one.
4. **Add to the project word list** appends the word to the project's first configured word list.
5. **Add to my personal word list** appends it to [your own list](CONFIG.md#your-personal-word-list),
   for every project.

One more action, **Exclude this file**, is offered once per file rather than per finding. It writes
a bare `spellotron:ignore-file` directive into the document, which stops checking the whole file. A
file whose format has no comment to hold a directive, plain `.json` included, is excluded instead
by an edit that adds its path to `[files] exclude` in `spellotron.toml`, shown for review before it
is applied.

Hovering a checked word explains it the way [`spellotron why --path`](#spellotron-why) would: the
verdict and the configuration layer that decided it.

The server reads the same `spellotron.toml` as the command line, file by file, so the editor and CI
agree. `--config`, `--directory`, and `--no-user-config` work here too, for editors that start the
server in an unexpected directory or that should use one particular file. Under `--no-user-config`,
adding a word to your personal word list is refused, because that session does not read the list.

## `spellotron completions`

```console
$ spellotron completions <SHELL>
```

Prints a completion script for `bash`, `elvish`, `fish`, `powershell`, or `zsh` to standard output.

```console
$ spellotron completions bash > /etc/bash_completion.d/spellotron
$ spellotron completions fish > ~/.config/fish/completions/spellotron.fish
```

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | success; for `check` no misspellings, and for `fix` nothing left uncorrected |
| 1 | `check` found misspellings, or `fix` left some behind |
| 2 | the tool could not run: no dictionary, bad configuration, unreadable file, usage error, a file `check` could not check or `fix` could not fix, or a directory entry under the selected paths that could not be read |

Code 2 lets CI tell a broken setup from a spelling mistake: a missing dictionary should be fixed by
installing one, not by adding words to a list.

`--help` and `--version` print to standard output and exit 0. A usage error prints to standard error
and exits 2.

## Environment

| Variable | Effect |
| --- | --- |
| `NO_COLOR` | any value turns color off |
| `TERM=dumb` | turns color off |
