import { readFileSync } from "node:fs";
import * as path from "node:path";

export function editorVersion(): string {
  return process.env.VSCODE_VERSION ?? defaultEditorVersion();
}

function defaultEditorVersion(): string {
  const versionsPath = path.resolve(__dirname, "..", "..", "tooling-versions.env");
  const prefix = "SPELLOTRON_TEST_EDITOR=";
  const records = readFileSync(versionsPath, "utf8")
    .split(/\r?\n/)
    .filter((line) => line.startsWith(prefix));
  const version = records[0]?.slice(prefix.length).trim();
  if (records.length !== 1 || !version) {
    throw new Error(`Expected exactly one nonempty ${prefix} record in ${versionsPath}`);
  }
  return version;
}
