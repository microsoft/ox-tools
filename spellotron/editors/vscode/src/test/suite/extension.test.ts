// The extension test: a real VS Code loads the spellotron extension, which starts the real server,
// and this asserts the diagnostics and quick fixes the editor guide promises — read back through
// the ordinary VS Code APIs a person's editor uses, not through the protocol directly.

import { strict as assert } from "node:assert";
import * as path from "node:path";

import * as vscode from "vscode";

const WORKSPACE = process.env.SPELLOTRON_WORKSPACE ?? "";

function delay(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

// Diagnostics arrive after the server starts, opens the document, and checks it, none of which is
// synchronous with opening the file. Poll until the predicate holds or the budget runs out.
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

async function pollCodeActions(uri: vscode.Uri, range: vscode.Range): Promise<vscode.CodeAction[]> {
  const deadline = Date.now() + 40_000;
  for (;;) {
    const offered = await vscode.commands.executeCommand<vscode.CodeAction[]>(
      "vscode.executeCodeActionProvider",
      uri,
      range,
    );
    if (offered && offered.length > 0) {
      return offered;
    }
    if (Date.now() > deadline) {
      throw new Error("timed out waiting for code actions from the server");
    }
    await delay(200);
  }
}

suite("spellotron VS Code extension", () => {
  const uri = vscode.Uri.file(path.join(WORKSPACE, "src.rs"));

  suiteSetup(async () => {
    const extension = vscode.extensions.getExtension("geeknoid.spellotron");
    assert.ok(extension, "the spellotron extension is present in the development host");
    await extension.activate();

    // Opening the file is what makes the client tell the server about it.
    const document = await vscode.workspace.openTextDocument(uri);
    await vscode.window.showTextDocument(document);
  });

  test("the server publishes one information diagnostic for the misspelling", async () => {
    const diagnostic = await waitFor(() => {
      // The problem-matcher test contributes diagnostics with no code; the server's carry the
      // finding kind as their code, which is how the two are told apart in one shared workspace.
      return vscode.languages
        .getDiagnostics(uri)
        .find((candidate) => candidate.code !== undefined && String(candidate.message).includes("wrold"));
    }, "a server diagnostic mentioning the misspelling");

    assert.equal(diagnostic.source, "spellotron", "the diagnostic is attributed to spellotron");
    assert.equal(diagnostic.code, "typo", "wrold is a known correction, so the kind is a typo");
    assert.equal(
      diagnostic.severity,
      vscode.DiagnosticSeverity.Information,
      "a misspelling is information, not an error",
    );
    assert.equal(diagnostic.range.start.line, 0, "the finding is on the first line");
    assert.equal(diagnostic.range.start.character, 7, "wrold starts at column 8");
  });

  test("the misspelling is offered a replacement and two ways to remember it", async () => {
    const diagnostic = await waitFor(
      () =>
        vscode.languages
          .getDiagnostics(uri)
          .find((candidate) => candidate.code !== undefined && String(candidate.message).includes("wrold")),
      "the server diagnostic",
    );

    const actions = await pollCodeActions(uri, diagnostic.range);

    const titles = actions.map((action) => action.title);

    assert.ok(
      titles.includes("Replace with the known correction `world`"),
      `no replacement quick fix; offered: ${titles.join(" | ")}`,
    );
    assert.ok(
      titles.includes("Add `wrold` to the project word list"),
      `no project word-list quick fix; offered: ${titles.join(" | ")}`,
    );
    assert.ok(
      titles.includes("Add `wrold` to my personal word list"),
      `no personal word-list quick fix; offered: ${titles.join(" | ")}`,
    );

    const replace = actions.find((action) => action.title === "Replace with the known correction `world`");
    assert.equal(replace?.kind?.value, vscode.CodeActionKind.QuickFix.value, "the replacement is a quick fix");
    assert.ok(replace?.edit, "the replacement carries a workspace edit");
  });

  test("applying the replacement corrects the buffer and clears the finding", async () => {
    const diagnostic = await waitFor(
      () =>
        vscode.languages
          .getDiagnostics(uri)
          .find((candidate) => candidate.code !== undefined && String(candidate.message).includes("wrold")),
      "the server diagnostic",
    );

    const actions = await pollCodeActions(uri, diagnostic.range);
    const replace = actions.find((action) => action.title === "Replace with the known correction `world`");
    assert.ok(replace?.edit, "a replacement with an edit is available");

    const applied = await vscode.workspace.applyEdit(replace.edit);
    assert.ok(applied, "the workspace edit applied");

    const corrected = await vscode.workspace.openTextDocument(uri);
    assert.equal(corrected.getText().trim(), "// the world", "the misspelling was replaced in the buffer");

    // The server rechecks the changed document; its typo diagnostic has to disappear.
    await waitFor(() => {
      const remaining = vscode.languages
        .getDiagnostics(uri)
        .filter((candidate) => candidate.code === "typo");
      return remaining.length === 0 ? true : undefined;
    }, "the corrected buffer to lose its server diagnostic");

    // Put the misspelling back so the task test still has something to find.
    const editor = await vscode.window.showTextDocument(corrected);
    await editor.edit((builder) => {
      builder.replace(new vscode.Range(0, 0, corrected.lineCount, 0), "// the wrold\n");
    });
    await corrected.save();
  });
});
