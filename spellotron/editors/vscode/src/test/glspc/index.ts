import { readdir } from "node:fs/promises";
import * as path from "node:path";

export async function run(): Promise<void> {
  const { default: Mocha } = await import("mocha");
  const mocha = new Mocha({ ui: "tdd", color: true, timeout: 60_000 });
  const suiteRoot = __dirname;
  const files = (await readdir(suiteRoot, { recursive: true })).filter((file) => file.endsWith(".test.js"));
  for (const file of files.sort()) {
    mocha.addFile(path.resolve(suiteRoot, file));
  }
  await new Promise<void>((resolve, reject) => {
    mocha.run((failures) => (failures > 0 ? reject(new Error(`${failures} test(s) failed`)) : resolve()));
  });
}
