# Mutation recipe system tests

## Purpose and boundaries

This suite runs the mutation-diff recipe through Just and the host shell.
It checks argument preservation for apostrophes and shell metacharacters,
Git/gamma failure propagation, retained failure diffs, impact skipping,
and GitHub artifact arguments. Git and gamma are native probes; no mutation
campaign or Git repository is used.

The suite is separate from Cargo tests. Cargo recipe contracts and snapshots
check generation in-process; this suite checks execution of the canonical
recipe templates by external tools.

## Prerequisites and execution

Use an explicitly provisioned Windows or Linux host with PowerShell 7.4 or newer,
Just 1.53.0 or newer, and the repository's Rust toolchain on `PATH`.
No credentials, network access, Cargo packages, or mutation tools are needed.
From the repository root, run:

```powershell
pwsh -NoProfile -File .\scripts\test-anvil-mutants-diff.Tests.ps1
```

The `regenerate-check` workflow runs the suite in dedicated Windows and Linux
jobs after provisioning Just and Rust through the existing Anvil setup action.
It is not part of `cargo test` or an Anvil check tier. Missing prerequisites
and failed assertions fail the suite rather than skip it.

## Isolation and budget

Each invocation owns a temporary directory containing the compiled harness,
probes, recipe, argument records, and diff. Child-only environment overrides
put probes first on `PATH`; they do not modify the parent environment.
The runner removes its directory on success or failure.

The suite compiles two small standard-library-only programs and runs five
recipe scenarios. Budget 30 seconds per invocation after toolchain provisioning.
CI limits execution to one minute and the entire provisioning job to 15 minutes.
