// The task test: run the very task the editor guide tells people to paste into .vscode/tasks.json,
// through VS Code's own task runner and problem-matcher engine, and assert the finding lands in the
// Problems panel pointing at the right place. This is the part T1 calls the least certain: the two
// regular expressions were only ever checked against `spellotron check` output by eye, never against
// the matcher that has to consume them.
//
// The finding is planted in a file that is never opened in an editor, so the language server never
// checks it. Every diagnostic on that file therefore comes from the problem matcher alone, with no
// server diagnostics to tell apart.

import { strict as assert } from "node:assert";
import { writeFileSync } from "node:fs";
import * as path from "node:path";

import * as vscode from "vscode";

const WORKSPACE = process.env.SPELLOTRON_WORKSPACE ?? "";

function delay(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

async function waitFor<T>(produce: () => T | undefined, what: string, budgetMs = 40_000): Promise<T> {
  const deadline = Date.now() + budgetMs;
  for (;;) {
    const value = produce();
    if (value !== undefined) {
      return value;
    }
    if (Date.now() > deadline) {
      throw new Error(`timed out waiting for ${what}`);
    }
    await delay(200);
  }
}

suite("spellotron VS Code task problem matcher", () => {
  const fileName = "matcher-target.rs";
  const uri = vscode.Uri.file(path.join(WORKSPACE, fileName));

  suiteSetup(() => {
    // A file the language server never sees, so nothing but the matcher writes diagnostics for it.
    writeFileSync(uri.fsPath, "// the wrold\n");
  });

  test("running the documented task turns `spellotron check` output into a problem", async () => {
    const tasks = await vscode.tasks.fetchTasks();
    const task = tasks.find((candidate) => candidate.name === "spellotron");
    assert.ok(task, "the workspace tasks.json contributes a task named spellotron");

    const ended = new Promise<void>((resolve) => {
      const subscription = vscode.tasks.onDidEndTask((event) => {
        if (event.execution.task.name === "spellotron") {
          subscription.dispose();
          resolve();
        }
      });
    });

    await vscode.tasks.executeTask(task);
    await ended;

    const diagnostic = await waitFor(() => {
      const found = vscode.languages.getDiagnostics(uri);
      // The matcher captures no code, which is exactly what separates it from a server diagnostic.
      return found.find((candidate) => candidate.code === undefined);
    }, "the problem matcher to produce a diagnostic");

    assert.ok(
      String(diagnostic.message).includes("wrold"),
      `the matcher captured the wrong message: ${diagnostic.message}`,
    );
    assert.equal(
      diagnostic.severity,
      vscode.DiagnosticSeverity.Information,
      "the matcher declares info severity",
    );
    assert.equal(diagnostic.range.start.line, 0, "the finding is on the first line");
    assert.equal(diagnostic.range.start.character, 7, "the column resolves to where wrold starts");

    // The whole point of fileLocation is that the captured path resolves to the real file; if it did
    // not, VS Code would have filed the problem against the wrong URI or dropped it.
    const filed = vscode.languages
      .getDiagnostics()
      .find(([diagnosticUri]) => diagnosticUri.fsPath === uri.fsPath);
    assert.ok(filed, "the problem was filed against the fixture file, so the path resolved");
  });
});
