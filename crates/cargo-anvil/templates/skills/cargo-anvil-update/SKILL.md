---
name: cargo-anvil-update
description: Finish and validate an existing automated Anvil-family update pull request.
license: MIT
---

# Update the adopted Anvil tool

The managing tool is the Cargo subcommand recorded as `tool` in the Anvil
manifest. The goal is to make the existing draft update PR ready for review
without changing its requested target version or merging it.

## Invariants

- Read the managing tool and version from the Anvil manifest.
- Never overwrite repository-owned customizations silently. Reconcile
  `.anvil-proposed` siblings intentionally.
- Fix only failures caused by the Anvil update. Do not refactor unrelated code,
  update unrelated dependencies, suppress or baseline findings, disable checks,
  or weaken lints.
- Never merge the pull request.

## Pull request contract

Keep the title:

```text
chore(anvil): update cargo-<tool> to <target-version>
```

Keep the body in this shape:

```text
Automated update of `cargo-<tool>` from `<current-version>` to `<target-version>`.

Generator: `cargo <tool>`
Validation:
- `<command>`: <result>

Remaining blockers: <none or exact blockers>
```

## Procedure

1. Read the manifest and confirm that the PR package is `cargo-<tool>`.
2. Review the generated diff and every `.anvil-proposed` file. Reconcile
   proposals into the customized files
   when needed, then remove resolved `.anvil-proposed` siblings.
3. Keep generated output and manual compatibility fixes in separate commits.
4. Preserve every adopted backend from the existing manifest when invoking the
   generator: pass each applicable `--backend` value, or `--no-backends` for a
   local-only adoption. Do not rely on remote autodetection.
5. Run `cargo <tool> --dry-run` with the same backend arguments and the
   repository's required Anvil validation recipes. Fix failures caused by this
   update and re-run the affected checks.
6. Update the draft pull request body with validation results and blockers.
