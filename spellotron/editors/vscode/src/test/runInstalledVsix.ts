// The same extension suite as runIntegration.ts, but against the extension as a user would get it:
// packaged into a .vsix and installed into a clean profile, rather than loaded from source. This is
// the "installed from a local build into a clean profile" half of the acceptance — it proves the
// packaged artifact, with its bundled language client, activates and works, not just the sources.

import { execFileSync, spawnSync } from "node:child_process";
import { cpSync, existsSync, mkdirSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import * as path from "node:path";

import {
  downloadAndUnzipVSCode,
  runTests,
  runVSCodeCommand,
} from "@vscode/test-electron";

import { editorVersion } from "./editorVersion";

const EXTENSION_ID = "geeknoid.spellotron";

async function main(): Promise<void> {
  const extensionRoot = path.resolve(__dirname, "..", "..");
  const testsRoot = path.resolve(extensionRoot, "..", "tests");

  const spellotron = resolveSpellotron(extensionRoot);

  // Build the publishable .vsix exactly as the packaging job does.
  const vsix = path.join(extensionRoot, ".vscode-test", "spellotron.vsix");
  mkdirSync(path.dirname(vsix), { recursive: true });
  const pack = spawnSync(
    process.execPath,
    [require.resolve("@vscode/vsce/vsce"), "package", "--out", vsix],
    { cwd: extensionRoot, stdio: "inherit", env: process.env },
  );
  if (pack.status !== 0) {
    throw new Error(`building the .vsix failed with status ${pack.status}`);
  }

  const version = editorVersion();
  const vscodeExecutablePath = await downloadAndUnzipVSCode(version);

  const testRoot = path.join(extensionRoot, ".vscode-test");
  const extensionsDir = path.join(testRoot, "vsix-extensions");
  const userDataDir = path.join(testRoot, "vsix-user-data");
  rmSync(extensionsDir, { recursive: true, force: true });
  rmSync(userDataDir, { recursive: true, force: true });
  mkdirSync(extensionsDir, { recursive: true });
  mkdirSync(userDataDir, { recursive: true });

  await runVSCodeCommand(
    ["--extensions-dir", extensionsDir, "--user-data-dir", userDataDir, "--install-extension", vsix, "--force"],
    { version, spawn: { stdio: "inherit", env: { ...process.env, DONT_PROMPT_WSL_INSTALL: "1" } } },
  );

  const installed = readdirSync(extensionsDir).find((entry) => entry.startsWith(`${EXTENSION_ID}-`));
  if (!installed) {
    throw new Error(`the installed extension was not found under ${extensionsDir}; install did not land`);
  }
  const installedPath = path.join(extensionsDir, installed);

  const workspace = path.join(extensionRoot, ".vscode-test-vsix-workspace");
  rmSync(workspace, { recursive: true, force: true });
  mkdirSync(path.join(workspace, ".vscode"), { recursive: true });
  cpSync(path.join(testsRoot, "fixtures", "project"), workspace, { recursive: true });
  cpSync(path.join(testsRoot, "fixtures", "tasks.json"), path.join(workspace, ".vscode", "tasks.json"));
  writeFileSync(
    path.join(workspace, ".vscode", "settings.json"),
    JSON.stringify({ "spellotron.path": spellotron, "spellotron.trace.server": "verbose" }, undefined, 2),
  );

  const binDir = path.dirname(spellotron);
  const childPath = `${binDir}${path.delimiter}${process.env.PATH ?? ""}`;

  await runTests({
    vscodeExecutablePath,
    // Load the installed copy, not the sources, so this exercises exactly what a user installs.
    extensionDevelopmentPath: installedPath,
    extensionTestsPath: path.resolve(__dirname, "suite", "index.js"),
    launchArgs: [
      workspace,
      "--user-data-dir",
      userDataDir,
      "--no-sandbox",
      "--disable-workspace-trust",
      "--skip-welcome",
      "--skip-release-notes",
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
  const name = process.platform === "win32" ? "spellotron.exe" : "spellotron";
  const built = path.resolve(extensionRoot, "..", "..", "..", "target", "release", name);
  if (existsSync(built)) {
    try {
      execFileSync(built, ["--version"], { stdio: "ignore" });
      return built;
    } catch {
      /* fall through */
    }
  }
  return name;
}

main().catch((error) => {
  console.error("installed-vsix integration run failed:", error);
  process.exit(1);
});
