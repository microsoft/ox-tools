// The Mocha entry point the Extension Host runs inside VS Code. It collects every compiled
// *.test.js beside it and reports through Mocha's TAP-free default reporter, failing the process
// when any test fails so `npm run test:integration` exits non-zero.

import { readdir } from "node:fs/promises";
import * as path from "node:path";

export async function run(): Promise<void> {
  const { default: Mocha } = await import("mocha");
  const mocha = new Mocha({ ui: "tdd", color: true, timeout: 60_000 });
  const suiteRoot = __dirname;

  const files = (await readdir(suiteRoot, { recursive: true })).filter((file) => file.endsWith(".test.js"));
  // A stable order so the extension suite, which restores the fixture it edits, runs before the
  // task suite that reads the same workspace.
  for (const file of files.sort()) {
    mocha.addFile(path.resolve(suiteRoot, file));
  }

  await new Promise<void>((resolve, reject) => {
    mocha.run((failures) => {
      if (failures > 0) {
        reject(new Error(`${failures} test(s) failed`));
      } else {
        resolve();
      }
    });
  });
}
