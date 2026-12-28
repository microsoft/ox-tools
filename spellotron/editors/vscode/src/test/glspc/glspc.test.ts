// The generic client, once configured, has to start spellotron and surface its diagnostics. This
// asserts exactly that, through the ordinary diagnostics API, with only the generic client loaded.

import { strict as assert } from "node:assert";
import * as path from "node:path";

import * as vscode from "vscode";

const WORKSPACE = process.env.SPELLOTRON_WORKSPACE ?? "";

function delay(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

async function waitFor<T>(produce: () => T | undefined, what: string, budgetMs = 60_000): Promise<T> {
  const deadline = Date.now() + budgetMs;
  for (;;) {
    const value = produce();
    if (value !== undefined) {
      return value;
    }
    if (Date.now() > deadline) {
      throw new Error(`timed out waiting for ${what}`);
    }
    await delay(250);
  }
}

suite("Generic LSP Client running spellotron", () => {
  const uri = vscode.Uri.file(path.join(WORKSPACE, "src.rs"));

  suiteSetup(async () => {
    const glspc = vscode.extensions.getExtension("llllvvuu.llllvvuu-glspc");
    assert.ok(glspc, "the Generic LSP Client extension is installed in the clean profile");
    await glspc.activate();

    // Opening the Rust file is what makes the generic client start the server for that language id.
    const document = await vscode.workspace.openTextDocument(uri);
    await vscode.window.showTextDocument(document);
  });

  test("the misspelling shows up as a diagnostic through the generic client", async () => {
    const diagnostic = await waitFor(
      () => vscode.languages.getDiagnostics(uri).find((candidate) => String(candidate.message).includes("wrold")),
      "a diagnostic from spellotron via the generic client",
    );

    assert.equal(
      diagnostic.severity,
      vscode.DiagnosticSeverity.Information,
      "spellotron publishes the misspelling at information severity",
    );
    assert.equal(diagnostic.range.start.line, 0, "the finding is on the first line");
    assert.equal(diagnostic.range.start.character, 7, "wrold starts at column 8");
  });
});
