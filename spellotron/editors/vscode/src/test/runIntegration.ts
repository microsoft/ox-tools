// Downloads a real VS Code, then launches it with this extension loaded and the Mocha suite in
// suite/index.js as the "tests" the Extension Host runs. Everything is kept in this directory's
// .vscode-test (the download and a clean user-data-dir) and .vscode-test-workspace (a throwaway
// project), so a run touches neither the machine's VS Code nor the user's profile.
//
// Run it with `npm run test:integration`. The spellotron binary is found on PATH; set
// SPELLOTRON_BIN to point the extension and the task at a specific build.

import { execFileSync } from "node:child_process";
import { cpSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import * as path from "node:path";

import { runTests } from "@vscode/test-electron";

import { editorVersion } from "./editorVersion";

async function main(): Promise<void> {
  const extensionRoot = path.resolve(__dirname, "..", "..");
  const testsRoot = path.resolve(extensionRoot, "..", "tests");

  // Resolve the checker once, so both the extension and the shell task see the same binary.
  const spellotron = resolveSpellotron(extensionRoot);

  const workspace = path.join(extensionRoot, ".vscode-test-workspace");
  rmSync(workspace, { recursive: true, force: true });
  mkdirSync(path.join(workspace, ".vscode"), { recursive: true });
  cpSync(path.join(testsRoot, "fixtures", "project"), workspace, { recursive: true });
  cpSync(path.join(testsRoot, "fixtures", "tasks.json"), path.join(workspace, ".vscode", "tasks.json"));

  // The extension resolves the binary from this setting before the PATH; naming it here makes the
  // run independent of what is or is not on PATH inside the downloaded VS Code.
  writeFileSync(
    path.join(workspace, ".vscode", "settings.json"),
    JSON.stringify({ "spellotron.path": spellotron, "spellotron.trace.server": "verbose" }, undefined, 2),
  );

  const extensionTestsPath = path.resolve(__dirname, "suite", "index.js");

  // The shell task runs `spellotron check`, so the directory holding the binary has to be on the
  // PATH the Extension Host hands to its child processes.
  const binDir = path.dirname(spellotron);
  const childPath = `${binDir}${path.delimiter}${process.env.PATH ?? ""}`;

  await runTests({
    // Pin a genuine Microsoft stable build. The version the update server hands back in some
    // environments is an internal fork whose fork bootstrap throws on SIGPIPE, which a language
    // client trips over; a pinned public build also makes the run reproducible.
    version: editorVersion(),
    extensionDevelopmentPath: extensionRoot,
    extensionTestsPath,
    launchArgs: [
      workspace,
      "--no-sandbox",
      "--disable-workspace-trust",
      "--skip-welcome",
      "--skip-release-notes",
      "--disable-telemetry",
      "--user-data-dir",
      path.join(extensionRoot, ".vscode-test", "user-data"),
    ],
    extensionTestsEnv: {
      ...process.env,
      PATH: childPath,
      SPELLOTRON_WORKSPACE: workspace,
      SPELLOTRON_BIN: spellotron,
    },
  });
}

function resolveSpellotron(extensionRoot: string): string {
  const configured = process.env.SPELLOTRON_BIN;
  if (configured && configured.length > 0) {
    return path.isAbsolute(configured) ? configured : path.resolve(configured);
  }

  // A repository checkout usually has a build already; prefer it over a system install so the test
  // exercises the code under review.
  const name = process.platform === "win32" ? "spellotron.exe" : "spellotron";
  const built = path.resolve(extensionRoot, "..", "..", "..", "target", "release", name);
  try {
    execFileSync(built, ["--version"], { stdio: "ignore" });
    return built;
  } catch {
    // Fall back to whatever `spellotron` is on the PATH.
    return name;
  }
}

main().catch((error) => {
  console.error("integration test run failed:", error);
  process.exit(1);
});
