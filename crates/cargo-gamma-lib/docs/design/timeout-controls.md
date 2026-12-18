# Cargo Gamma Timeout Controls

## Purpose

`cargo-gamma` derives per-binary test timeouts from each binary's unmutated baseline duration (`min(max(baseline * multiplier, floor), ...)`), and by default retries suspected timeouts, stalls, and memory limits up to `CONFIRM_ROUNDS` times (`exec/verdict.rs`). On suites with slow test binaries or many infinite-loop mutants, uncapped budgets, repeated confirmations, and continuing to probe after a timeout can dominate campaign wall time.

The timeout controls are four opt-in settings that bound per-binary budgets, cap confirmation launches, short-circuit probing on timeout, and optionally recheck `Timeout` mutants after the main sweep so genuine hangs can be separated from slow-but-passing or killed mutants without silently distorting default-run comparability.

## Opt-in controls and defaults

| CLI flag | `gamma.toml` key | Default | Scope | Where parsed / applied |
| --- | --- | --- | --- | --- |
| `--maximum-test-timeout <SECONDS>` | `maximum-test-timeout` | `None` (uncapped) | Sweep calibration & per-mutant override | `commands/cli.rs`, `config.rs`, `exec/test_binary.rs` |
| `--stop-on-timeout` | *(CLI-only)* | `false` | Per-mutant probing | `commands/cli.rs`, `exec/sweep/staged.rs` |
| `--max-confirmations <N>` | *(CLI-only)* | `None` (`CONFIRM_ROUNDS = 2` resource retries + 1 enumeration control per probe) | Per-mutant across all probing stages | `commands/cli.rs`, `exec/sweep/staged.rs`, `exec/verdict.rs` |
| `--recheck-timeouts <SECONDS>` | `recheck-timeouts` | `None` (disabled) | Post-sweep recheck pass | `commands/cli.rs`, `config.rs`, `exec/measure.rs`, `exec/sweep.rs` |

### Budget bounds (`--maximum-test-timeout` / `maximum-test-timeout`)

- `MeasureArgs::validate_timeouts` (`crates/cargo-gamma-lib/src/commands/cli.rs`) and `Config::validate` (`crates/cargo-gamma-lib/src/config.rs`) reject configurations where `minimum-test-timeout` exceeds `maximum-test-timeout`.
- `bounded_budget` in `crates/cargo-gamma-lib/src/exec/test_binary.rs` computes `baseline.mul_f64(multiplier).max(floor)`, then clamps with `.min(ceiling)` when `timeout_ceiling` is `Some`. This applies in `apportion` (initial calibration) and `TestBinary::budget_for` (per-mutant multiplier overrides). `CaseTimings::budget` (`crates/cargo-gamma-lib/src/exec/sweep/case_timings.rs`) scales the stored uncapped calibration budget (or the uncapped override budget) by the passing sample fraction (clamped to `[floor, whole]`) and applies `.min(ceiling)` last.
- When a suspected timeout triggers a confirmation retry in `exec/verdict.rs`, `Suspicion::checking` calls `Attempt::lengthened`, which multiplies the attempt's `timeout` by `CONFIRM_FACTOR` (`3`), so a timeout confirmation still receives 3x the capped first-attempt budget. A suspected stall is checked with `Attempt::patient` instead, which scales the stall silence window by the same factor and leaves `timeout` unchanged.

### Early exit on timeout (`--stop-on-timeout`)

- By default (`false`), a `Verdict::TimedOut` or `Verdict::Stalled(_)` during probing does not short-circuit remaining tests or binaries for that mutant.
- When `stop_on_timeout` is `true`, `probe_kill` (`Exact` and `Inferred` stages) and `Execution::binaries` (`Binaries` and `Fallback` stages) in `crates/cargo-gamma-lib/src/exec/sweep/staged.rs` immediately return `terminal_judgement(binary, verdict)` on `Verdict::TimedOut` or `Verdict::Stalled(_)`, settling the mutant as `Outcome::Timeout`.

## Confirmation accounting across probing stages

- Each queued mutant carries a `PendingState` whose `probes: ProbeState` (`crates/cargo-gamma-lib/src/exec/sweep/staged.rs`) persists across all four stages (`Stage::Exact`, `Stage::Inferred`, `Stage::Binaries`, `Stage::Fallback`).
- `ProbeState.confirmations: usize` starts at `0` and tracks the cumulative number of confirmation launches consumed by that mutant across all stages.
- Before each binary execution in `Execution::execute` (`crates/cargo-gamma-lib/src/exec/sweep/staged.rs`), the per-run `ConfirmBudget` (`crates/cargo-gamma-lib/src/exec/verdict.rs`) is selected:
  - `max_confirmations == Some(0)` with `permit_enumeration_control == true`: `ConfirmBudget::EnumerationOnly` (0 resource retries, 1 unmutated enumeration-attribution control permitted).
  - `max_confirmations == Some(limit)`: `ConfirmBudget::Capped(limit.saturating_sub(*confirmations))` (shared across resource retries and any unmutated enumeration-attribution control).
  - `max_confirmations == None`: `ConfirmBudget::Default` (up to `CONFIRM_ROUNDS = 2` resource retries, plus 1 unmutated enumeration-attribution control when needed).
- `run_binary_observed` (`crates/cargo-gamma-lib/src/exec/verdict.rs`) counts every non-first attempt in `run_binary_with_confirm_budget` and returns `(BinaryRun, confirmations_used)`. `Execution::execute` adds `confirmations_used` to `state.confirmations`.
- If `Verdict::TestEnumerationFailed` occurs when `!budget.permits_enumeration_control(confirmations_used)`, `run_binary_with_confirm_budget` returns `Verdict::Unjudged(...)`, which `terminal_judgement` (`crates/cargo-gamma-lib/src/exec/sweep.rs`) maps to `Outcome::Pending` with the diagnostic note.

## Recheck pass (`--recheck-timeouts` / `recheck-timeouts`)

When `recheck_timeouts` is `Some(recheck_budget)`, `sweep_phase` and `resume_testing` in `crates/cargo-gamma-lib/src/exec/measure.rs` invoke `recheck_timeouts` (`crates/cargo-gamma-lib/src/exec/sweep.rs`) after the main sweep:

1. **Candidate selection**: selects every non-baseline (`ordinal != 0`) mutant with `outcome == Outcome::Timeout` and `timeout_recheck.is_none()`. If none match, returns `Ok(None)`.
2. **Masking**: any other `Outcome::Pending` mutants in the plan are temporarily set to `Outcome::Ignored` during the recheck sweep and restored afterward; selected mutants are reset to `Outcome::Pending`.
3. **Probe configuration**: every `TestBinary` in the recheck `Reachability` gets `budget = Some(recheck_budget)`. `test_all_with_clock_and_control` runs with `timeout_floor = recheck_budget`, `timeout_ceiling = Some(recheck_budget)`, `max_confirmations = Some(0)`, `stop_on_timeout = false`, `stall = Stall::NONE`, and `permit_enumeration_control = true`. Each probe therefore runs one capped attempt (`ConfirmBudget::EnumerationOnly`: 0 resource retries, plus 1 unmutated enumeration control if enumeration fails), and timeouts do not short-circuit remaining probes for the mutant.
4. **Classifications (`TimeoutRecheck` in `crates/cargo-gamma-lib/src/model/mutant.rs`)**:
   - `Outcome::Killed` -> `Some(TimeoutRecheck::Killed)` (JSON `"killed"`, console/summary `(recheck)`).
   - `Outcome::Timeout` -> `Some(TimeoutRecheck::Hang)` (JSON `"hang"`, console/summary `(hang)`).
   - `Outcome::Survived` -> `Some(TimeoutRecheck::Slow)` (JSON `"slow"`, console/summary `(slow)`).
   - Other terminal outcomes (for example `Outcome::OutOfMemory` or `Outcome::Flaky`) -> `None` (untagged).
5. **What "unjudged" means**: if a rechecked mutant remains `Outcome::Pending` (for example because `Verdict::Unjudged` occurred when confirmation budget was exhausted or the run was interrupted), `restore_or_tag_recheck` (`crates/cargo-gamma-lib/src/exec/sweep.rs`) restores `mutant.outcome = Outcome::Timeout` and `mutant.timeout_recheck = None`. During checkpointing, `recheck_timeouts` records only sweep cost (`work.checkpoint_sweep(cost)`) rather than writing a mutant verdict to the journal, so the mutant stays `Timeout` with `timeout_recheck: None`. If the run is interrupted, resume rechecks it again. If the run finishes, the campaign completes and publishes it as an untagged `Timeout` with its first-sweep elapsed time, just as the main sweep publishes an unjudged mutant as `Pending` instead of holding the campaign open.

## Saved reports and merge

- `Mutant.timeout_recheck: Option<TimeoutRecheck>` (`crates/cargo-gamma-lib/src/model/mutant.rs`) is copied to `MutantResult.timeout_recheck` in `render_with_first_line_offset` (`crates/cargo-gamma-lib/src/elements/report.rs`).
- `reason_for` (`crates/cargo-gamma-lib/src/elements/report.rs`) appends ` (hang)`, ` (slow)`, or ` (recheck)` to `status_reason` (or emits the tag alone when no base reason exists) so the HTML viewer's detail pane distinguishes rechecked mutants.
- `MutantResult` is annotated with `#[serde(rename_all = "camelCase")]`, and `timeout_recheck` uses `#[serde(default, skip_serializing_if = "Option::is_none")]`. The JSON property name is `timeoutRecheck`; it is omitted for untagged mutants and defaults to `None` when deserializing legacy reports that lack the field.
- During `cargo gamma merge`, `rebuild_mutant` in `crates/cargo-gamma-lib/src/merge/union.rs` constructs the merged `MutantResult` with `timeout_recheck: verdict.mutant.timeout_recheck`, taking the tag from the winning verdict alongside `status`, `status_reason`, `duration`, and `killed_by`, while taking rendering fields (`mutator_name`, `location`, `replacement`, `description`) from the selected presentation.
- Completed campaign records (`last-gamma-run.json`, `crates/cargo-gamma-lib/src/discover/record.rs`) store `timeout_recheck: Option<TimeoutRecheck>` per `Entry` (JSON key `timeout_recheck`, omitted when `None` and defaulting to `None` on legacy records), and `RecordedOutcome` exposes it via `RunRecord::outcomes()`.
- `surviving_mutants` (`crates/cargo-gamma-lib/src/elements/digest.rs`), used by `--only-survivors`, admits `Survived` mutants tagged `TimeoutRecheck::Slow` alongside untagged `Survived` mutants while keeping timeout and out-of-memory resource outcomes excluded.

## Resume and journal replay

- `TestingState::is_settled` (`crates/cargo-gamma-lib/src/exec/testing_state.rs`) returns `false` if any mutant is `Outcome::Pending`, or if `settings.recheck_timeouts.is_some()` and any non-baseline mutant has `outcome == Outcome::Timeout && timeout_recheck.is_none()`.
- `validate_resumed_environment` (`crates/cargo-gamma-lib/src/commands/run.rs`) runs environment validation whenever `!state.is_settled()`. Consequently, a recheck-only resume (main sweep finished, untagged `Timeout` mutants awaiting recheck) still validates the inherited environment and prepared artifacts; once all `Timeout` mutants are rechecked (or when `recheck_timeouts` is `None`), `is_settled()` is `true` and publication-only resume skips environment validation.
- Journal replay (`crates/cargo-gamma-lib/src/exec/testing_state.rs`) allows a mutant at `Outcome::Timeout` with `timeout_recheck.is_none()` to transition to either a tagged recheck verdict (`settled_mutant.timeout_recheck.is_some()`) or an untagged non-`Timeout` terminal outcome (`settled_mutant.outcome != Outcome::Timeout`, such as `Outcome::OutOfMemory`). Any subsequent verdict for that mutant is rejected as conflicting.

## Cache policy identity

- `cache_context` (`crates/cargo-gamma-lib/src/commands/run.rs`) forwards `maximum_test_timeout`, `recheck_timeouts`, `max_confirmations`, and `stop_on_timeout` into `discover::Context` (`crates/cargo-gamma-lib/src/discover/record.rs`).
- `context_in` (`crates/cargo-gamma-lib/src/discover/record.rs`) appends `;timeout_ceiling=...`, `;recheck_timeouts=...`, `;max_confirmations=...`, and `;stop_on_timeout=true` to the policy digest string whenever the corresponding control is set, ensuring campaigns with different timeout-control policies do not share a cache policy identity.
