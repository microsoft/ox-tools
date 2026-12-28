import * as vscode from "vscode";
import {
  LanguageClient,
  LanguageClientOptions,
  ServerOptions,
} from "vscode-languageclient/node";

import { findOnPath } from "./binary.js";

let client: LanguageClient | undefined;

export async function activate(context: vscode.ExtensionContext): Promise<void> {
  context.subscriptions.push(
    vscode.commands.registerCommand("spellotron.restart", async () => {
      await stop();
      await start(context);
    }),
  );

  // A change to either setting is a change to which process should be running, and the client can
  // only be told either of them at the point it is created.
  context.subscriptions.push(
    vscode.workspace.onDidChangeConfiguration(async (event) => {
      if (event.affectsConfiguration("spellotron")) {
        await stop();
        await start(context);
      }
    }),
  );

  await start(context);
}

export async function deactivate(): Promise<void> {
  await stop();
}

async function start(context: vscode.ExtensionContext): Promise<void> {
  const command = resolveBinary();
  if (command === undefined) {
    const choice = await vscode.window.showErrorMessage(
      "spellotron was not found on the PATH, and the spellotron.path setting is empty. " +
        "Install the binary, or point the setting at it.",
      "Open the setting",
      "How to install",
    );

    if (choice === "Open the setting") {
      await vscode.commands.executeCommand("workbench.action.openSettings", "spellotron.path");
    } else if (choice === "How to install") {
      await vscode.env.openExternal(
        vscode.Uri.parse("https://github.com/microsoft/ox-tools#installing"),
      );
    }

    return;
  }

  const server: ServerOptions = {
    command,
    args: ["lsp"],
    // No `transport` is set on purpose. `spellotron lsp` speaks the protocol over standard input
    // and output, which is vscode-languageclient's default for a command, and naming
    // `TransportKind.stdio` here is not a no-op: for a command server the client then appends a
    // `--stdio` argument, which `spellotron lsp` rejects, so the server exits before it can answer.
  };

  const options: LanguageClientOptions = {
    // Every file the editor has open is offered to the server, which decides what it can extract
    // from each one. Listing languages here instead would mean this extension and the checker
    // disagreeing about what is checkable every time a language is added to the checker.
    documentSelector: [{ scheme: "file" }],
    outputChannelName: "spellotron",
    // A misspelled comment is not an error, and the language it is written in is not the language
    // the file is written in, so nothing here is per-language.
    synchronize: {
      fileEvents: vscode.workspace.createFileSystemWatcher("**/spellotron.toml"),
    },
  };

  client = new LanguageClient("spellotron", "spellotron", server, options);
  context.subscriptions.push(client);
  await client.start();
}

async function stop(): Promise<void> {
  const running = client;
  client = undefined;

  if (running !== undefined) {
    await running.stop();
  }
}

function resolveBinary(): string | undefined {
  const configured = vscode.workspace.getConfiguration("spellotron").get<string>("path")?.trim();

  // A configured path is an instruction rather than a hint, so it is used as given and reported as
  // missing if it is wrong, instead of quietly falling back to whatever is on the PATH.
  if (configured !== undefined && configured !== "") {
    return configured;
  }

  return findOnPath("spellotron");
}
