// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! GitHub Actions backend files: composite actions, reusable workflows, and
//! root workflows, each an owned file gated on [`Backend::GitHub`].
//!
//! Holds the embedded templates and registry functions.

use crate::backend::Backend;
use crate::catalog::Artifact;

/// Embedded body of the shared setup composite action.
const SETUP_ACTION: &str = include_str!("../../../templates/github/setup-action.yml");

/// GitHub problem matcher that promotes Just recipe failures to annotations.
const JUST_PROBLEM_MATCHER: &str = include_str!("../../../templates/github/just-problem-matcher.json");

/// Shared composite action that runs any Anvil group.
const RUN_GROUP_ACTION: &str = include_str!("../../../templates/github/run-group-action.yml");

/// Shared composite action that publishes dynamic failure commit statuses.
const REPORT_STATUS_ACTION: &str = include_str!("../../../templates/github/report-status-action.yml");

/// Embedded body of the cargo-delta impact composite action.
const IMPACT_ACTION: &str = include_str!("../../../templates/github/impact-action.yml");

/// Embedded body of the PR reusable workflow.
const PR_IMPL_WORKFLOW: &str = include_str!("../../../templates/github/pr-impl-workflow.yml");

/// Embedded body of the scheduled reusable workflow.
const SCHEDULED_IMPL_WORKFLOW: &str = include_str!("../../../templates/github/scheduled-impl-workflow.yml");

/// Embedded body of the PR root workflow.
const PR_ROOT_WORKFLOW: &str = include_str!("../../../templates/github/pr-root-workflow.yml");

/// Embedded body of the scheduled root workflow.
const SCHEDULED_ROOT_WORKFLOW: &str = include_str!("../../../templates/github/scheduled-root-workflow.yml");

/// Embedded body of the opt-in Anvil update root workflow.
const UPDATE_ROOT_WORKFLOW: &str = include_str!("../../../templates/github/update-root-workflow.yml");

/// Embedded body of the Codecov policy configuration.
const CODECOV_CONFIG: &str = include_str!("../../../templates/github/codecov.yml");

/// Review guidance consumed by GitHub Copilot code review as an agent skill.
const CODE_REVIEW_SKILL: &str = include_str!("../../../templates/github/code-review-skill.md");

/// Test review rules linked from the code review skill.
const TEST_REVIEW_RULES: &str = include_str!("../../../templates/github/test-review.md");

/// `.anvil/github/actions/setup/action.yml`.
#[inline]
#[must_use]
pub fn setup_action() -> Artifact {
    Artifact::backend_file(Backend::GitHub, ".anvil/github/actions/setup/action.yml", SETUP_ACTION)
}

/// `.anvil/github/actions/setup/just-problem-matcher.json`.
#[inline]
#[must_use]
pub fn just_problem_matcher() -> Artifact {
    Artifact::backend_file(
        Backend::GitHub,
        ".anvil/github/actions/setup/just-problem-matcher.json",
        JUST_PROBLEM_MATCHER,
    )
}

/// `.anvil/github/actions/run-group/action.yml`.
#[inline]
#[must_use]
pub fn run_group_action() -> Artifact {
    Artifact::backend_file(Backend::GitHub, ".anvil/github/actions/run-group/action.yml", RUN_GROUP_ACTION)
}

/// `.anvil/github/actions/report-status/action.yml`.
#[inline]
#[must_use]
pub fn report_status_action() -> Artifact {
    Artifact::backend_file(
        Backend::GitHub,
        ".anvil/github/actions/report-status/action.yml",
        REPORT_STATUS_ACTION,
    )
}

/// `.anvil/github/actions/impact/action.yml`.
#[must_use]
pub fn impact_action() -> Artifact {
    Artifact::backend_file(Backend::GitHub, ".anvil/github/actions/impact/action.yml", IMPACT_ACTION)
}

/// `.github/workflows/anvil-pr-impl.yml` — the PR reusable workflow.
#[must_use]
pub fn pr_impl_workflow() -> Artifact {
    Artifact::backend_file(Backend::GitHub, ".github/workflows/anvil-pr-impl.yml", PR_IMPL_WORKFLOW)
}

/// `.github/workflows/anvil-scheduled-impl.yml` — the scheduled reusable workflow.
#[must_use]
pub fn scheduled_impl_workflow() -> Artifact {
    Artifact::backend_file(
        Backend::GitHub,
        ".github/workflows/anvil-scheduled-impl.yml",
        SCHEDULED_IMPL_WORKFLOW,
    )
}

/// `.github/workflows/anvil-pr.yml` — the PR root workflow.
#[must_use]
pub fn pr_root_workflow() -> Artifact {
    Artifact::backend_file(Backend::GitHub, ".github/workflows/anvil-pr.yml", PR_ROOT_WORKFLOW)
}

/// `.github/workflows/anvil-scheduled.yml` — the scheduled root workflow.
#[must_use]
pub fn scheduled_root_workflow() -> Artifact {
    Artifact::backend_file(Backend::GitHub, ".github/workflows/anvil-scheduled.yml", SCHEDULED_ROOT_WORKFLOW)
}

/// Opt-in Anvil update root workflow, emitted at `.github/workflows/anvil-update.yml`.
#[must_use]
pub fn update_root_workflow() -> Artifact {
    Artifact::backend_file(Backend::GitHub, ".github/workflows/anvil-update.yml", UPDATE_ROOT_WORKFLOW)
}

/// `codecov.yml` — informative-only Codecov configuration with manual notifications.
#[must_use]
pub fn codecov_config() -> Artifact {
    Artifact::backend_file(Backend::GitHub, "codecov.yml", CODECOV_CONFIG)
}

/// `.github/skills/code-review/SKILL.md` — review guidance for PR reviewers.
#[must_use]
pub fn code_review_skill() -> Artifact {
    Artifact::backend_file(Backend::GitHub, ".github/skills/code-review/SKILL.md", CODE_REVIEW_SKILL)
}

/// `.github/skills/code-review/test-review.md` — test review guidance linked from the skill.
#[must_use]
pub fn test_review_rules() -> Artifact {
    Artifact::backend_file(Backend::GitHub, ".github/skills/code-review/test-review.md", TEST_REVIEW_RULES)
}

/// All GitHub backend artifacts in emission order.
#[must_use]
pub(crate) fn all() -> Vec<Artifact> {
    vec![
        setup_action(),
        just_problem_matcher(),
        run_group_action(),
        report_status_action(),
        impact_action(),
        pr_impl_workflow(),
        scheduled_impl_workflow(),
        pr_root_workflow(),
        scheduled_root_workflow(),
        update_root_workflow(),
        codecov_config(),
        code_review_skill(),
        test_review_rules(),
    ]
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    #[cfg(windows)]
    use std::env::var_os;
    use std::fs;
    use std::path::PathBuf;
    use std::process::{Command, ExitStatus};

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn artifacts_keep_their_emission_order() {
        let paths: Vec<_> = all()
            .into_iter()
            .map(|artifact| match artifact {
                Artifact::OwnedFile(spec) => spec.path,
                Artifact::OwnedFileSection(_) | Artifact::Region(_) => {
                    panic!("GitHub artifacts must be owned files")
                }
            })
            .collect();
        assert_eq!(
            paths,
            [
                ".anvil/github/actions/setup/action.yml",
                ".anvil/github/actions/setup/just-problem-matcher.json",
                ".anvil/github/actions/run-group/action.yml",
                ".anvil/github/actions/report-status/action.yml",
                ".anvil/github/actions/impact/action.yml",
                ".github/workflows/anvil-pr-impl.yml",
                ".github/workflows/anvil-scheduled-impl.yml",
                ".github/workflows/anvil-pr.yml",
                ".github/workflows/anvil-scheduled.yml",
                ".github/workflows/anvil-update.yml",
                "codecov.yml",
                ".github/skills/code-review/SKILL.md",
                ".github/skills/code-review/test-review.md",
            ]
        );
    }

    #[test]
    fn update_root_is_opt_in_manual_dispatch_only() {
        let Artifact::OwnedFile(spec) = update_root_workflow() else {
            panic!("update root must be an owned file");
        };
        assert_eq!(spec.gate, Some(Backend::GitHub));
        assert!(spec.body.contains("workflow_dispatch: {}"));
        assert!(!spec.body.contains("\n  schedule:"));
        assert!(spec.body.contains("contents: write"));
        assert!(spec.body.contains("pull-requests: write"));
    }

    #[test]
    fn update_workflow_isolates_generation_from_publication() {
        let Artifact::OwnedFile(spec) = update_root_workflow() else {
            panic!("update workflow must be an owned file");
        };
        let jobs = spec.body.split_once("\njobs:\n").unwrap().1;
        let (generate, publish) = jobs.split_once("\n  publish:\n").unwrap();
        assert!(generate.contains("persist-credentials: false"));
        assert!(generate.contains("cargo search \"$package\""));
        assert!(generate.contains("python3 - \"$current\" \"$latest\""));
        assert!(!generate.contains("sort -V"));
        assert!(generate.contains("--limit 1000 --json title,headRefName"));
        assert!(generate.contains("backend_args+=(--backend github)"));
        assert!(generate.contains("backend_args+=(--backend ado)"));
        assert!(generate.contains("backend_args+=(--no-backends)"));
        assert!(generate.contains("git diff --binary"));
        assert!(!generate.contains("contents: write"));
        assert!(publish.contains("contents: write"));
        assert!(!publish.contains("issues: write"));
        assert!(publish.contains("secrets.ANVIL_PUBLISH_TOKEN"));
        assert!(publish.contains("token: ${{ secrets.ANVIL_PUBLISH_TOKEN }}"));
        assert!(publish.contains("GH_TOKEN: ${{ secrets.ANVIL_PUBLISH_TOKEN }}"));
        assert!(publish.contains("git apply --index"));
        assert!(publish.contains("printf -v body"));
        assert!(publish.contains("vars.ANVIL_UPDATE_AGENT != 'copilot'"));
        assert!(publish.contains("ANVIL_UPDATE_AGENT == 'copilot'"));
        assert!(publish.contains("secrets.ANVIL_AGENT_TOKEN"));
        assert!(publish.contains("/agents/repos/$GITHUB_REPOSITORY/tasks"));
        assert!(publish.contains("create_pull_request: true"));
        assert!(!publish.contains("copilot-swe-agent[bot]"));
        assert!(!publish.contains("/issues/$PR_NUMBER/assignees"));
        assert!(publish.contains(".github/skills/cargo-anvil-update/SKILL.md"));
        assert!(spec.body.contains("cargo \"$tool\""));
        assert!(spec.body.contains("gh pr create --draft"));
        assert!(!spec.body.contains(".ps1"));
        assert!(!spec.body.contains("pulls.merge"));
    }

    #[test]
    fn update_workflow_uses_semver_ordering() {
        if Command::new("python3").arg("--version").output().is_err() {
            return;
        }

        let script = UPDATE_ROOT_WORKFLOW
            .split_once("          python3 - \"$current\" \"$latest\" <<'PY'\n")
            .expect("update workflow must contain the SemVer check")
            .1
            .split_once("\n          PY")
            .expect("SemVer check must close its Python heredoc")
            .0
            .lines()
            .map(|line| line.strip_prefix("          ").unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n");
        let dir = tempdir().expect("create temporary test directory");
        let path = dir.path().join("semver.py");
        fs::write(&path, script).expect("write generated SemVer check");

        for (current, latest, accepted) in [
            ("1.0.0-rc.1", "1.0.0", true),
            ("1.0.0-alpha.2", "1.0.0-alpha.10", true),
            ("1.0.0", "1.0.0-rc.1", false),
            ("1.0.0-alpha.10", "1.0.0-alpha.2", false),
        ] {
            let status = Command::new("python3")
                .arg(&path)
                .arg(current)
                .arg(latest)
                .status()
                .expect("execute generated SemVer check");
            assert_eq!(status.success(), accepted, "{current} -> {latest}");
        }
    }

    #[test]
    fn setup_installs_the_checkout_toolchain_before_cargo_backed_steps() {
        let toolchain = SETUP_ACTION
            .find("    - name: Install checkout Rust toolchain\n")
            .expect("setup action must install the checkout-selected toolchain");
        let just = SETUP_ACTION
            .find("    - name: Install just\n")
            .expect("setup action must install just");
        let tools = SETUP_ACTION
            .find("    - name: Install anvil toolchains + tools\n")
            .expect("setup action must install Anvil prerequisites");

        assert!(toolchain < just);
        assert!(toolchain < tools);
        assert!(SETUP_ACTION.contains("run: rustup toolchain install --profile minimal"));
    }

    fn run_group_step_for_group(group: &str, fake_output: &str, fake_status: i32) -> (ExitStatus, String) {
        let temp = tempdir().expect("the test must be able to create a temporary action workspace");
        let output_path = temp.path().join("github-output");
        let harness = r#"
just() {
  printf 'invoked_recipe=%s\n' "$1" >> "$GITHUB_OUTPUT"
  if [[ -n "$FAKE_JUST_OUTPUT" ]]; then
    printf '%s\n' "$FAKE_JUST_OUTPUT"
  fi
  return "$FAKE_JUST_STATUS"
}
export -f just
"#;
        let action = RUN_GROUP_ACTION.replace("\r\n", "\n");
        let run_step = action
            .split_once("    - name: Run Anvil group\n")
            .expect("group action should contain its run step")
            .1;
        let script = run_step
            .split_once("      run: |\n")
            .expect("group run step should contain an inline script")
            .1
            .split_once("\n    - ")
            .expect("group run step should be followed by another action step")
            .0
            .lines()
            .map(|line| line.strip_prefix("        ").unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n");
        let program = format!("{harness}\n{script}");
        #[cfg(windows)]
        let bash =
            PathBuf::from(var_os("ProgramFiles").expect("Git for Windows must be installed under Program Files on Windows test runners"))
                .join("Git")
                .join("bin")
                .join("bash.exe");
        #[cfg(not(windows))]
        let bash = PathBuf::from("bash");
        let status = Command::new(bash)
            .args(["-c", &program])
            .current_dir(temp.path())
            .env("ANVIL_GROUP", group)
            .env("FAKE_JUST_OUTPUT", fake_output)
            .env("FAKE_JUST_STATUS", fake_status.to_string())
            .env("GITHUB_OUTPUT", "github-output")
            .env("RUNNER_TEMP", ".")
            .status()
            .expect("bash must be available because generated GitHub group actions require it");
        let outputs = fs::read_to_string(output_path).expect("the group script must write GitHub step outputs");
        (status, outputs)
    }

    fn run_group_step(fake_output: &str, fake_status: i32) -> (ExitStatus, String) {
        run_group_step_for_group("pr-fast", fake_output, fake_status)
    }

    #[test]
    #[cfg_attr(miri, ignore = "uses filesystem and subprocesses; miri isolation forbids them")]
    fn run_group_step_exports_success() {
        let (status, outputs) = run_group_step("all checks passed", 0);

        assert!(
            status.success(),
            "a successful group must return success after exporting its result"
        );
        assert!(outputs.contains("invoked_recipe=anvil-pr-fast"));
        assert!(outputs.contains("failed_recipe=anvil-pr-fast"));
        assert!(outputs.contains("exit_code=0"));
    }

    #[test]
    #[cfg_attr(miri, ignore = "uses filesystem and subprocesses; miri isolation forbids them")]
    fn run_group_step_invokes_scheduled_fanout_without_nested_wrapper() {
        let (status, outputs) = run_group_step_for_group("scheduled-test", "all checks passed", 0);

        assert!(status.success());
        assert!(outputs.contains("invoked_recipe=_anvil-scheduled-test"));
        assert!(outputs.contains("failed_recipe=anvil-scheduled-test"));
    }

    #[test]
    #[cfg_attr(miri, ignore = "uses filesystem and subprocesses; miri isolation forbids them")]
    fn run_group_step_exports_terminal_recipe_failure() {
        let diagnostic = "error: recipe `anvil-license-headers` failed with exit code 17";
        let (status, outputs) = run_group_step(diagnostic, 17);

        assert_eq!(status.code(), Some(17), "the recipe-running step must return Just's status");
        assert!(outputs.contains("failed_recipe=anvil-license-headers"));
        assert!(outputs.contains("exit_code=17"));
    }

    #[test]
    #[cfg_attr(miri, ignore = "uses filesystem and subprocesses; miri isolation forbids them")]
    fn run_group_step_exports_line_recipe_failure() {
        let diagnostic = "error: recipe `anvil-license-headers` failed on line 42 with exit code 17";
        let (status, outputs) = run_group_step(diagnostic, 17);

        assert_eq!(status.code(), Some(17), "the recipe-running step must return Just's status");
        assert!(outputs.contains("failed_recipe=anvil-license-headers"));
        assert!(outputs.contains("exit_code=17"));
    }

    #[test]
    #[cfg_attr(miri, ignore = "uses filesystem and subprocesses; miri isolation forbids them")]
    fn run_group_step_falls_back_to_group_without_terminal_diagnostic() {
        let (status, outputs) = run_group_step("unexpected tool failure", 9);

        assert_eq!(status.code(), Some(9), "the recipe-running step must return Just's status");
        assert!(outputs.contains("failed_recipe=anvil-pr-fast"));
        assert!(outputs.contains("exit_code=9"));
    }

    #[cfg_attr(
        miri,
        ignore = "native and cargo-careful retain the full generated-workflow contract scan; focused workflow tests preserve Miri coverage"
    )]
    #[test]
    #[cfg_attr(miri, ignore = "uses filesystem and subprocesses; miri isolation forbids them")]
    #[expect(clippy::too_many_lines, reason = "keeps the reporter lifecycle scenarios together")]
    fn status_script_manages_failure_lifecycle() {
        let action = REPORT_STATUS_ACTION.replace("\r\n", "\n");
        let script = action
            .split_once("        script: |\n")
            .expect("status action should contain an inline script")
            .1
            .lines()
            .map(|line| line.strip_prefix("          ").unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n");
        let harness = format!("const workflowScript = {script:?};\n")
            + r##"
const assert = require("node:assert/strict");
const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor;
const run = new AsyncFunction("github", "context", "process", workflowScript);

const baseContext = {
  repo: { owner: "microsoft", repo: "ox-tools" },
  payload: { pull_request: { head: { sha: "head-sha" } } },
};
const baseEnv = {
  ANVIL_GROUP: "pr-fast",
  ANVIL_SETUP_OUTCOME: "success",
  ANVIL_EXIT_CODE: "17",
  ANVIL_FAILED_RECIPE: "anvil-license-headers",
  RUNNER_OS: "Linux",
  RUNNER_ARCH: "X64",
  GITHUB_SERVER_URL: "https://github.com",
  GITHUB_REPOSITORY: "microsoft/ox-tools",
  GITHUB_RUN_ID: "42",
};
const GITHUB_MAX_STATUS_PAGE_SIZE = 100;
const OVER_LIMIT_RECIPE_LENGTH = 150;

async function scenario({ env = {}, history = [], context = baseContext } = {}) {
  const calls = { paginate: [], publish: [] };
  const github = {
    paginate: async (method, args) => {
      calls.paginate.push({ method, args });
      return history;
    },
    rest: {
      repos: {
        listCommitStatusesForRef: function listCommitStatusesForRef() {},
        createCommitStatus: async args => calls.publish.push(args),
      },
    },
  };
  const process = { env: { ...baseEnv, ...env } };
  let error;
  try {
    await run(github, context, process);
  } catch (caught) {
    error = caught;
  }
  return { calls, error };
}

(async () => {
  const groupMarker = "#anvil-group=pr-fast";
  const staleContext = "Anvil / clippy [pr-fast] (linux-x64)";
  const failure = await scenario({
    history: [
      {
        context: staleContext,
        state: "failure",
        target_url: `https://github.com/microsoft/ox-tools/actions/runs/41${groupMarker}`,
      },
      {
        context: staleContext,
        state: "success",
        target_url: `https://github.com/microsoft/ox-tools/actions/runs/40${groupMarker}`,
      },
      {
        context: "Anvil / already-clear [pr-fast] (linux-x64)",
        state: "success",
        target_url: `https://github.com/microsoft/ox-tools/actions/runs/41${groupMarker}`,
      },
      {
        context: "Anvil / already-clear [pr-fast] (linux-x64)",
        state: "failure",
        target_url: `https://github.com/microsoft/ox-tools/actions/runs/40${groupMarker}`,
      },
      {
        context: "Anvil / license-headers [pr-test] (linux-x64)",
        state: "failure",
        target_url: "https://github.com/microsoft/ox-tools/actions/runs/41#anvil-group=pr-test",
      },
      {
        context: "Anvil / other-runner [pr-fast] (windows-x64)",
        state: "failure",
        target_url: `https://github.com/microsoft/ox-tools/actions/runs/41${groupMarker}`,
      },
    ],
  });
  assert.equal(failure.error, undefined);
  assert.equal(failure.calls.paginate.length, 1);
  assert.equal(failure.calls.paginate[0].args.ref, "head-sha");
  assert.equal(
    failure.calls.paginate[0].args.per_page,
    GITHUB_MAX_STATUS_PAGE_SIZE,
  );
  assert.equal(failure.calls.publish.length, 2);
  assert.deepEqual(failure.calls.publish[0], {
    owner: "microsoft",
    repo: "ox-tools",
    sha: "head-sha",
    state: "failure",
    context: "Anvil / license-headers [pr-fast] (linux-x64)",
    description: "license-headers failed",
    target_url: `https://github.com/microsoft/ox-tools/actions/runs/42${groupMarker}`,
  });
  assert.equal(failure.calls.publish[1].context, staleContext);
  assert.equal(failure.calls.publish[1].state, "success");
  assert.equal(failure.calls.publish[1].description, "superseded by license-headers");

  const clean = await scenario({
    env: { ANVIL_EXIT_CODE: "0", ANVIL_FAILED_RECIPE: "" },
    history: [
      {
        context: staleContext,
        state: "error",
        target_url: `https://github.com/microsoft/ox-tools/actions/runs/41${groupMarker}`,
      },
    ],
  });
  assert.equal(clean.calls.publish.length, 1);
  assert.equal(clean.calls.publish[0].context, staleContext);
  assert.equal(clean.calls.publish[0].state, "success");
  assert.equal(clean.calls.publish[0].description, "superseded: all pr-fast recipes passed");

  const setup = await scenario({
    env: { ANVIL_SETUP_OUTCOME: "failure", ANVIL_EXIT_CODE: "", ANVIL_FAILED_RECIPE: "" },
  });
  assert.equal(setup.calls.publish.length, 1);
  assert.equal(setup.calls.publish[0].state, "error");
  assert.equal(setup.calls.publish[0].context, "Anvil / pr-fast setup [pr-fast] (linux-x64)");
  assert.equal(setup.calls.publish[0].description, "setup failed before pr-fast ran");

  const noResult = await scenario({
    env: { ANVIL_EXIT_CODE: "", ANVIL_FAILED_RECIPE: "" },
  });
  assert.equal(noResult.calls.publish.length, 1);
  assert.equal(noResult.calls.publish[0].state, "error");
  assert.equal(noResult.calls.publish[0].context, "Anvil / pr-fast no result [pr-fast] (linux-x64)");

  // Deliberately exceed the API context limit to verify label-only truncation.
  const longRecipe = `anvil-${"x".repeat(OVER_LIMIT_RECIPE_LENGTH)}`;
  const truncated = await scenario({ env: { ANVIL_FAILED_RECIPE: longRecipe } });
  assert.equal(truncated.calls.publish[0].context.length, 100);
  assert.match(truncated.calls.publish[0].context, /^Anvil \/ x+ \[pr-fast\] \(linux-x64\)$/);

  const missingPullRequest = await scenario({ context: { repo: baseContext.repo, payload: {} } });
  assert.match(
    missingPullRequest.error.message,
    /requires a pull_request event with a head SHA/,
  );
  assert.equal(missingPullRequest.calls.paginate.length, 0);
  assert.equal(missingPullRequest.calls.publish.length, 0);
})().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
"##;

        if Command::new("node").arg("--version").output().is_err() {
            return;
        }

        let dir = tempdir().expect("create temporary test directory");
        let path = dir.path().join("report-status.test.cjs");
        fs::write(&path, harness).expect("write status reporter behavior test");
        let output = Command::new("node")
            .arg(&path)
            .output()
            .expect("execute generated status reporter behavior test");
        assert!(
            output.status.success(),
            "generated status reporter behavior test failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "uses filesystem and subprocesses; miri isolation forbids them")]
    fn scheduled_failure_script_upserts_marker_owned_issues() {
        let script = SCHEDULED_IMPL_WORKFLOW
            .split_once("          script: |\n")
            .expect("scheduled workflow should contain an inline script")
            .1
            .lines()
            .take_while(|line| line.is_empty() || line.starts_with("            "))
            .map(|line| line.strip_prefix("            ").unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n");
        let harness = format!("const workflowScript = {script:?};\n")
            + r#"
const assert = require("node:assert/strict");
// github-script executes an asynchronous body with injected runtime values.
// Model only the github/context/process values this script uses; the API client
// remains mocked rather than recreating the complete action runtime or Node image.
const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor;
const run = new AsyncFunction("github", "context", "process", workflowScript);
const marker = "<!-- anvil scheduled failure -->";
const searchableMarker = marker.replace(/^<!--\s*|\s*-->$/g, "");
const title = "[Anvil] Scheduled checks failed";
const context = {
  serverUrl: "https://github.com",
  repo: { owner: "microsoft", repo: "ox-tools" },
  runId: 42,
};
const expectedQuery = `repo:${context.repo.owner}/${context.repo.repo} is:issue is:open in:body "${searchableMarker}"`;

async function scenario(items) {
  const calls = { search: [], create: [], comment: [] };
  const github = {
    rest: {
      search: {
        issuesAndPullRequests: async args => {
          calls.search.push(args);
          return { data: { items: args.q === expectedQuery ? items : [] } };
        },
      },
      issues: {
        create: async args => calls.create.push(args),
        createComment: async args => calls.comment.push(args),
      },
    },
  };
  const process = {
    env: {
      ANVIL_JOB_RESULTS: JSON.stringify({
        "scheduled-test": { result: "failure" },
        "scheduled-advisories": { result: "success" },
        "scheduled-runtime-analysis": { result: "cancelled" },
        "scheduled-exhaustive": { result: "failure" },
      }),
    },
  };
  await run(github, context, process);
  return calls;
}

(async () => {
  const created = await scenario([]);
  assert.equal(created.search.length, 1);
  assert.equal(created.search[0].q, expectedQuery);
  assert.equal(created.create.length, 1);
  assert.equal(created.comment.length, 0);
  assert.equal(created.create[0].title, title);
  assert.match(created.create[0].body, new RegExp(marker));
  assert.match(created.create[0].body, /- `scheduled-test`/);
  assert.match(created.create[0].body, /- `scheduled-exhaustive`/);
  assert.doesNotMatch(created.create[0].body, /scheduled-advisories/);
  assert.doesNotMatch(created.create[0].body, /scheduled-runtime-analysis/);
  assert.match(
    created.create[0].body,
    /https:\/\/github\.com\/microsoft\/ox-tools\/actions\/runs\/42/,
  );

  const existing = await scenario([
    { number: 17, title: "Maintainer-renamed incident", body: marker },
  ]);
  assert.equal(existing.create.length, 0);
  assert.equal(existing.comment.length, 1);
  assert.equal(existing.comment[0].issue_number, 17);

  const collision = await scenario([
    { number: 23, title, body: "A human-authored issue without the marker." },
  ]);
  assert.equal(collision.create.length, 1);
  assert.equal(collision.comment.length, 0);
})().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
"#;

        if Command::new("node").arg("--version").output().is_err() {
            return;
        }

        let dir = tempdir().expect("create temporary test directory");
        let path = dir.path().join("scheduled-failure.test.cjs");
        fs::write(&path, harness).expect("write JavaScript behavior test");
        let output = Command::new("node")
            .arg(&path)
            .output()
            .expect("execute generated github-script behavior test");
        assert!(
            output.status.success(),
            "generated github-script behavior test failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
