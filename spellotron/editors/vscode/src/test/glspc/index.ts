import * as path from "node:path";

import { glob } from "glob";
import Mocha from "mocha";

export async function run(): Promise<void> {
  const mocha = new Mocha({ ui: "tdd", color: true, timeout: 60_000 });
  const suiteRoot = __dirname;
  const files = await glob("**/*.test.js", { cwd: suiteRoot });
  for (const file of files.sort()) {
    mocha.addFile(path.resolve(suiteRoot, file));
  }
  await new Promise<void>((resolve, reject) => {
    mocha.run((failures) => (failures > 0 ? reject(new Error(`${failures} test(s) failed`)) : resolve()));
  });
}
