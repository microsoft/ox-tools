---
name: cargo-anvil-update
description: Finish and validate an existing automated Anvil-family update pull request.
license: MIT
---

# Finish an Anvil update

The workflow supplies the managing tool, exact current and target versions,
generator command, adopted backends, target branch, and pull request title.
Treat those inputs as authoritative. Do not rediscover or change them.

## Invariants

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

Generator: `<generator-command>`
Validation:
- `<command>`: <result>

Remaining blockers: <none or exact blockers>
```

## Procedure

1. Run the exact generator command supplied by the workflow.
2. Review the generated diff and every `.anvil-proposed` file. Reconcile
   proposals into the customized files
   when needed, then remove resolved `.anvil-proposed` siblings.
3. Keep generated output and manual compatibility fixes in separate commits.
4. Run the supplied generator command with `--dry-run` and the repository's
   required Anvil validation recipes. Fix failures caused by this update and
   re-run the affected checks.
5. Update the pull request body with validation results and blockers.
