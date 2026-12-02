import { createHash } from "node:crypto";
import { isAbsolute } from "node:path";
import * as vscode from "vscode";
import { cellIdentity, Cli, notebookMetadata } from "./cli";
import type { NotebookMetadata, Output } from "./cli";

const scheme = "turbobook";
const notebookType = "turbobook-session";
const suffix = ".turbobook-session";

function configuredCli(): Cli {
  return new Cli(vscode.workspace.getConfiguration("turbobook").get("executable", "turbobook"));
}

function sourceDigest(source: string): string {
  return createHash("sha256").update(source.replaceAll("\r\n", "\n")).digest("hex");
}

class SessionFiles implements vscode.FileSystemProvider, vscode.Disposable {
  private readonly changes = new vscode.EventEmitter<vscode.FileChangeEvent[]>();
  private readonly modified = new Map<string, number>();
  private readonly initial = new Map<string, NotebookMetadata>();
  readonly onDidChangeFile = this.changes.event;

  seed(uri: vscode.Uri, data: NotebookMetadata): void {
    this.initial.set(uri.toString(), data);
  }

  dispose(): void {
    this.changes.dispose();
  }

  refresh(uri: vscode.Uri): void {
    const key = uri.toString();
    this.modified.set(key, Math.max(Date.now(), (this.modified.get(key) ?? 0) + 1));
    this.changes.fire([{ type: vscode.FileChangeType.Changed, uri }]);
  }

  watch(uri: vscode.Uri): vscode.Disposable {
    return new vscode.Disposable(() => this.modified.delete(uri.toString()));
  }

  stat(uri: vscode.Uri): vscode.FileStat {
    this.session(uri);
    return { type: vscode.FileType.File, ctime: 0, mtime: this.modified.get(uri.toString()) ?? 0, size: 0 };
  }

  async readFile(uri: vscode.Uri): Promise<Uint8Array> {
    const session = this.session(uri);
    const key = uri.toString();
    const initial = this.initial.get(key);
    this.initial.delete(key);
    const data = initial ?? await configuredCli().status({ session });
    return Buffer.from(JSON.stringify(data));
  }

  readDirectory(): [string, vscode.FileType][] {
    throw vscode.FileSystemError.NoPermissions();
  }

  createDirectory(): void {
    throw vscode.FileSystemError.NoPermissions();
  }

  writeFile(): void {
    throw vscode.FileSystemError.NoPermissions();
  }

  delete(): void {
    throw vscode.FileSystemError.NoPermissions();
  }

  rename(): void {
    throw vscode.FileSystemError.NoPermissions();
  }

  private session(uri: vscode.Uri): string {
    if (uri.scheme !== scheme || !uri.path.endsWith(suffix) || !/^[a-f0-9]{32}$/.test(uri.query)) {
      throw vscode.FileSystemError.FileNotFound(uri);
    }
    return uri.query;
  }
}

function resultNotice(text: string): vscode.NotebookCellOutput {
  return new vscode.NotebookCellOutput([vscode.NotebookCellOutputItem.text(text)]);
}

function renderOutput(output: Output): vscode.NotebookCellOutput {
  const { text = output.data?.["text/plain"] ?? "" } = output;
  const png = output.data?.["image/png"];
  if (png) {
    return new vscode.NotebookCellOutput([
      new vscode.NotebookCellOutputItem(Buffer.from(png, "base64"), "image/png"),
      vscode.NotebookCellOutputItem.text(text),
    ]);
  }
  if (output.type === "stdout") {
    return new vscode.NotebookCellOutput([vscode.NotebookCellOutputItem.stdout(text)]);
  }
  if (output.type === "stderr" || output.type === "error") {
    return new vscode.NotebookCellOutput([
      vscode.NotebookCellOutputItem.stderr(output.traceback?.join("") || text),
    ]);
  }
  return new vscode.NotebookCellOutput([vscode.NotebookCellOutputItem.text(text)]);
}

const serializer: vscode.NotebookSerializer = {
  deserializeNotebook(content) {
    const data = notebookMetadata.parse(JSON.parse(new TextDecoder().decode(content)));
    return new vscode.NotebookData(data.cells.map((cell) => {
      const code = new vscode.NotebookCellData(vscode.NotebookCellKind.Code, cell.source, "python");
      code.metadata = { id: cell.id, revision: cell.revision, sourceDigest: sourceDigest(cell.source) };
      if (cell.outputs.count > 0) {
        code.outputs = [resultNotice(`Saved outputs (${cell.outputs.count}). View them in Turbobook.`)];
      }
      return code;
    }));
  },
  serializeNotebook() {
    throw vscode.FileSystemError.NoPermissions("Save the notebook from Turbobook.");
  },
};

async function executeCell(cell: vscode.NotebookCell, controller: vscode.NotebookController): Promise<void> {
  const identity = cellIdentity.parse(cell.metadata);
  if (cell.metadata.sourceDigest !== sourceDigest(cell.document.getText())) {
    throw new Error("The cell source differs from the live snapshot. Refresh before running it.");
  }
  const execution = controller.createNotebookCellExecution(cell);
  execution.start(Date.now());
  let succeeded = false;
  try {
    const cli = configuredCli();
    const session = cell.notebook.uri.query;
    const { run, pause } = await cli.run(session, identity);
    succeeded = run.outcome === "succeeded";
    const preview = await cli.preview(session, run.id);
    const outputs = preview.outputs.map((item) => item.kind === "complete"
      ? renderOutput(item.output)
      : resultNotice([item.text, `Full output is available in Turbobook for run ${run.id}.`].filter(Boolean).join("\n")));
    if (preview.count > outputs.length) {
      outputs.push(resultNotice(`Showing ${outputs.length} of ${preview.count} outputs. View run ${run.id} in Turbobook.`));
    }
    await execution.replaceOutput(outputs);
    const status = pause ? `Queue paused (${pause.reason}).` : `Run ${run.outcome}.`;
    vscode.window.setStatusBarMessage(`Turbobook ${run.id}. ${status}`, 6500);
  } catch (error) {
    await execution.replaceOutput([
      new vscode.NotebookCellOutput([vscode.NotebookCellOutputItem.stderr(errorMessage(error))]),
    ]);
  } finally {
    execution.end(succeeded, Date.now());
  }
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export function activate(context: vscode.ExtensionContext): void {
  const files = new SessionFiles();
  const controller = vscode.notebooks.createNotebookController("live-session", notebookType, "Turbobook Session");
  controller.supportedLanguages = ["python"];
  controller.executeHandler = async (cells, notebook) => {
    const [cell] = cells;
    if (notebook.uri.scheme !== scheme || !cell || cells.length !== 1) {
      void vscode.window.showErrorMessage("Run one existing cell in a Turbobook live notebook.");
      return;
    }
    try {
      await executeCell(cell, controller);
    } catch (error) {
      void vscode.window.showErrorMessage(errorMessage(error));
    }
  };

  context.subscriptions.push(
    files,
    controller,
    vscode.workspace.registerFileSystemProvider(scheme, files, { isReadonly: true, isCaseSensitive: true }),
    vscode.workspace.registerNotebookSerializer(notebookType, serializer, { transientOutputs: true }),
    vscode.commands.registerCommand("turbobook.openSession", async (argument: unknown) => {
      try {
        const notebook = argument ?? (await vscode.window.showOpenDialog({
          title: "Open a live Turbobook notebook",
          filters: { "Turbobook notebook": ["tb"] },
          canSelectMany: false,
        }))?.[0]?.fsPath;
        if (notebook === undefined) {
          return;
        }
        if (typeof notebook !== "string" || !isAbsolute(notebook) || !notebook.endsWith(".tb")) {
          throw new Error("Select an absolute .tb notebook path.");
        }
        const live = await configuredCli().status({ notebook });
        const file = vscode.Uri.file(live.path);
        const uri = file.with({
          scheme,
          path: file.path.replace(/\.tb$/, "") + suffix,
          query: live.id,
        });
        const alreadyOpen = vscode.workspace.notebookDocuments.find((document) => document.uri.toString() === uri.toString());
        if (alreadyOpen) {
          files.refresh(uri);
          return await vscode.window.showNotebookDocument(alreadyOpen);
        }
        files.seed(uri, live);
        const document = await vscode.workspace.openNotebookDocument(uri);
        return await vscode.window.showNotebookDocument(document);
      } catch (error) {
        void vscode.window.showErrorMessage(errorMessage(error));
      }
    }),
    vscode.commands.registerCommand("turbobook.refreshSession", () => {
      const uri = vscode.window.activeNotebookEditor?.notebook.uri;
      if (uri?.scheme === scheme) {
        files.refresh(uri);
      } else {
        void vscode.window.showErrorMessage("Open a Turbobook live notebook first.");
      }
    }),
  );
}
