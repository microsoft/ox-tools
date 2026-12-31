# AI Agents Guidelines

Code in this repository should follow the guidelines specified in the [Microsoft Rust Guidelines](https://microsoft.github.io/rust-guidelines/agents/all.txt).

## Spelling

The spell checker is `cargo-spellotron`, configured by `spellotron.toml`. Project-specific words are in
`words.txt`, one word per line, kept sorted. A lowercase entry matches any casing; an entry containing a
capital must match exactly.

## Changelogs

Do not manually edit `CHANGELOG.md` files. Changelogs are automatically updated on release.

## Tool Versioning

When creating a PR that changes a tool's externally observable behavior,
suggest an appropriate version bump for each affected tool if the PR does not
already include one. Call out whether the new behavior will remain unpublished
until a separate release. Do not silently expand the PR into a release unless
the user requests it or a repository rule requires it.

Use `.\scripts\release-crate.ps1 <crate> -Version <new-version>` for requested
version bumps so the crate version, generated changelog, README, and
`Cargo.lock` stay synchronized.

## cargo-anvil Versioning

When a PR changes cargo-anvil's catalog (including template-only updates),
include an appropriate `cargo-anvil` crate version bump in the same PR. Use
`.\scripts\release-crate.ps1 cargo-anvil -Version <new-version>` to update
the version and generate the changelog, then regenerate the Anvil artifacts,
snapshots, and `.anvil/manifest.toml` from the updated sources.

A changed `catalog_checksum` with an unchanged `tool_version` in
`.anvil/manifest.toml`, compared with the PR base, is likely a bug: a version bump
may be missing. Keep the crate version, `Cargo.lock`, and generated manifest
metadata synchronized; do not hand-edit `.anvil/manifest.toml` to fix this.

Do not ship an `ox-tools` tool update and a `cargo-anvil` update that references
the new tool version in the same PR. Any Cargo tool minimum referenced by
`cargo-anvil` must already have a matching release published and available on
`crates.io` before merging the `cargo-anvil` change that introduces or requires
it, because `cargo-anvil` validation installs those Cargo tools from `crates.io`
to validate the new version.

Publishing a new version of a tool does not require publishing a new
`cargo-anvil`. `cargo-anvil` declares minimum required tool versions in
`crates/cargo-anvil/templates/justfiles/anvil/setup/versions.just` and installs
newer versions when available; users only need to run `just anvil-setup` to
install the latest version. If `cargo-anvil` itself does not need to change (for
example, to use new features of the tool), do not touch `cargo-anvil`.

When `cargo-anvil` does need to raise a minimum tool version, wait until that
tool version is published on `crates.io`, then update its minimum version in
`crates/cargo-anvil/templates/justfiles/anvil/setup/versions.just`, bump
`cargo-anvil` with
`.\scripts\release-crate.ps1 cargo-anvil -Version <new-version>`, and
regenerate the Anvil artifacts, snapshots, and `.anvil/manifest.toml`.

Dependabot intentionally continues updating generated GitHub Actions in this
source repository. Apply those pin changes to cargo-anvil's source templates,
then bump the crate version and regenerate the workflows and manifest metadata;
do not merge a generated-file-only update.

## Design Docs Are Part of the Source

Each crate's design is captured under `crates/<crate>/docs/`, kept in
lockstep with the code (as pioneered by `cargo-anvil` and
`cargo-coverage-gate`). Design is the contract; code is the realization.

This is prospective, not a retroactive invariant: new crates land with a
design doc (see [New features and new crates](#new-features-and-new-crates)),
and pre-existing crates without one (e.g. `automation`, `cargo-heather`,
`cargo_ensure_no_cyclic_deps`) are brought into compliance opportunistically
when substantially changed — not in a single sweep.

### Layout

- `docs/design/README.md` — the top-level conceptual design: the problem,
  guiding principles, and the user-visible shape (UX, inputs/outputs,
  exit-code semantics, configuration, CI integration, cross-cutting
  concerns, out-of-scope). Named `README.md` so it renders as the
  `docs/design/` landing page on GitHub and ADO. For larger crates, split
  detail into companion docs (e.g. `docs/design/<topic>.md`) linked from
  it.
- Optional `docs/principles.md` - basic principles of the crate, should not be
  edited by agents, unless specifically directed by the user, and even
  in those cases, intent should be verified with the user to change the
  principle.
- Optionally, a crate may keep implementation plans under
  `docs/implementation-plans/NNNN.md` (rolling, zero-padded) to sequence
  large multi-commit efforts. They are never required — skip them for small
  crates or self-contained changes.

### Why they exist

1. **Review aid** — a human or AI reviewer can validate the solution
   end-to-end without reading every file.
2. **AI-friendly evolution** — future agentic changes start from a
   current, accurate spec instead of reverse-engineering intent, which
   lowers the cost of every later review/refactor pass.

### Rules for changes

When you implement a change in a crate:

- **If an externally observable contract changes** (behavior, UX, exit
  codes, config shape, output format, public API), update that crate's
  design doc in the *same* change.
- **If the change is purely internal** (refactor with no contract delta,
  dependency bump, test-only), no doc update is required — but fix any
  design drift you notice opportunistically.
- Make sure that the change does not go against the crate's principles
  if they exist (`docs/principles.md`)

### Don't reference design docs from code

Design docs are a review and evolution aid, not a stable API. Do **not**
cite design sections from rustdoc, code comments, or other source
(e.g. "see design §6.5"): it couples the code to the doc's structure and
blocks reorganizing the design without churning source. References flow
one way — design docs may point at code, not the reverse. Link between
design docs freely.

The codebase is mid-migration to this rule: some existing rustdoc (notably
under `crates/cargo-anvil/src/`) still carries section-anchored references
(`§N`). Remove those anchors opportunistically when you touch nearby code —
there is no need for a dedicated sweep.

### New features and new crates

- A new user-facing feature starts with a design-doc update (or a new
  companion doc) *before or alongside* the implementation.
- A new crate lands with at least `docs/design/README.md`. Add a
  crate-level `AGENTS.md` only if the crate has rules beyond this root
  file (e.g. extra CI gates); it need not restate the shared policy.

### Don't delete the design docs

The design docs — and any implementation plans — are intentional,
persistent artifacts. Don't remove `docs/` to "clean up" — keeping them
in sync is far cheaper than regenerating that context on every review or
extension.

## Maintainability

### Evidence before complexity

Review feedback is a claim to verify, not an instruction to implement its
suggested design. Identify the broken contract and demonstrate the wrong outcome
in a supported configuration, through a focused reproduction or conclusive
code-level evidence. Distinguish observed failures from hypothetical risks;
passing CI alone does not disprove a defect.

Prefer deletion, reuse, and small local corrections over new abstractions,
configuration knobs, fallback chains, or environment provisioning. Explain why
any added complexity is necessary for the demonstrated problem. Push back on
unsupported scenarios and speculative hardening, but do not defer proven
regressions introduced by the PR. Keep regression coverage focused on the
contract rather than building a new framework for an edge case.

### Expect messages

While it is fine to use `.expect()`, the precondition is that it is either a programming error (the caller did something wrong)
or a situation that can never happen (in the absence of bugs). The expect-message must document either what the caller did wrong
in their code or why we believe the situation could never happen.

This is bad code: `self_span.get(self_offset..).expect("self_offset out of bounds")` - it does not explain what the caller did
wrong and it does not explain why we believe this access can never be out of bounds.

This is good code: `self_span.get(self_offset..).expect("guarded by min() above to never exceed span length")` - this explains
why we believe the operation can never cause an out of bounds access.
