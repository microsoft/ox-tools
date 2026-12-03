// End-to-end test of the "As a language server" recipe: the third-party Generic LSP Client
// extension (llllvvuu.llllvvuu-glspc), configured exactly as the editor guide describes, starting
// `spellotron lsp` and showing its diagnostics. This is the route T1 says was taken from that
// extension's documentation and never run; here it is installed into a clean profile and run.
//
// The spellotron extension in this repository is deliberately NOT loaded, so every diagnostic on the
// fixture comes from the generic client talking to the server, not from our own extension.

import { spawnSync } from "node:child_process";
import { cpSync, mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import * as path from "node:path";

import {
  downloadAndUnzipVSCode,
  resolveCliArgsFromVSCodeExecutablePath,
  runTests,
} from "@vscode/test-electron";

const GLSPC_ID = "llllvvuu.llllvvuu-glspc";

async function main(): Promise<void> {
  const extensionRoot = path.resolve(__dirname, "..", "..");
  const testsRoot = path.resolve(extensionRoot, "..", "tests");

  const spellotron = process.env.SPELLOTRON_BIN
    ? (path.isAbsolute(process.env.SPELLOTRON_BIN) ? process.env.SPELLOTRON_BIN : path.resolve(process.env.SPELLOTRON_BIN))
    : path.resolve(extensionRoot, "..", "..", "..", "target", "release", "spellotron");

  const vscodeExecutablePath = await downloadAndUnzipVSCode(process.env.VSCODE_VERSION ?? "1.96.4");
  const [cli, ...cliArgs] = resolveCliArgsFromVSCodeExecutablePath(vscodeExecutablePath);

  const testRoot = path.join(extensionRoot, ".vscode-test");
  const extensionsDir = path.join(testRoot, "glspc-extensions");
  const userDataDir = path.join(testRoot, "glspc-user-data");
  rmSync(extensionsDir, { recursive: true, force: true });
  rmSync(userDataDir, { recursive: true, force: true });
  mkdirSync(extensionsDir, { recursive: true });
  mkdirSync(userDataDir, { recursive: true });

  // Install the real generic client into the clean profile the test will use. WSL builds of the CLI
  // otherwise stop to ask whether to run the Linux build; the env var answers that once.
  const install = spawnSync(
    cli,
    [...cliArgs, "--extensions-dir", extensionsDir, "--user-data-dir", userDataDir, "--install-extension", GLSPC_ID, "--force"],
    { stdio: "inherit", env: { ...process.env, DONT_PROMPT_WSL_INSTALL: "1" } },
  );
  if (install.status !== 0) {
    throw new Error(`installing ${GLSPC_ID} failed with status ${install.status}`);
  }

  // Load the freshly installed generic client as the single extension under test. Naming its folder
  // as the development path loads exactly that extension and nothing else, which keeps the fixture's
  // only source of diagnostics the generic client talking to spellotron.
  const installed = readdirSync(extensionsDir).find((entry) => entry.startsWith(`${GLSPC_ID}-`));
  if (!installed) {
    throw new Error(`could not find the installed ${GLSPC_ID} under ${extensionsDir}`);
  }
  const glspcExtensionPath = path.join(extensionsDir, installed);

  const workspace = path.join(extensionRoot, ".vscode-test-glspc-workspace");
  rmSync(workspace, { recursive: true, force: true });
  mkdirSync(path.join(workspace, ".vscode"), { recursive: true });
  cpSync(path.join(testsRoot, "fixtures", "project"), workspace, { recursive: true });

  // The recipe's settings, taken from the same fixture the documentation is checked against, with
  // only the command pointed at the build under test. Reading them rather than writing them here
  // means the test cannot drift from what the page tells people to paste.
  const documented = JSON.parse(readFileSync(path.join(testsRoot, "fixtures", "glspc-settings.json"), "utf8"));
  const settings = { ...documented, "glspc.serverCommand": spellotron };
  writeFileSync(path.join(workspace, ".vscode", "settings.json"), JSON.stringify(settings, undefined, 2));

  await runTests({
    vscodeExecutablePath,
    // The generic client, loaded as the only development extension, is the whole system under test.
    extensionDevelopmentPath: glspcExtensionPath,
    extensionTestsPath: path.resolve(__dirname, "glspc", "index.js"),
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
      SPELLOTRON_WORKSPACE: workspace,
      SPELLOTRON_BIN: spellotron,
    },
  });
}

main().catch((error) => {
  console.error("glspc integration run failed:", error);
  process.exit(1);
});
