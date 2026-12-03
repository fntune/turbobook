import { createHash } from "node:crypto";
import { isAbsolute } from "node:path";
import { inspect } from "node:util";
import * as vscode from "vscode";
import { z } from "zod";
import { cellIdentity, Cli, CliError, notebookMetadata } from "./cli";
import type { NotebookMetadata, Output, OutputPreview } from "./cli";

const scheme = "turbobook";
const notebookType = "turbobook-session";
const suffix = ".turbobook-session";
const cellMetadata = cellIdentity.extend({ sourceDigest: z.string() });

function configuredCli(): Cli {
  return new Cli(vscode.workspace.getConfiguration("turbobook").get("executable", "turbobook"));
}

function sourceDigest(source: string): string {
  return createHash("sha256").update(source.replaceAll("\r\n", "\n")).digest("hex");
}

function sessionFingerprint(id: string): string {
  return createHash("sha256").update(id).digest("hex");
}

interface LiveFile {
  readonly session: string;
  content: Uint8Array;
  modified: number;
  appliedRequest: number;
}

export class SessionFiles implements vscode.FileSystemProvider, vscode.Disposable {
  private readonly changes = new vscode.EventEmitter<vscode.FileChangeEvent[]>();
  private readonly opened = new Map<string, LiveFile>();
  private nextRequest = 0;
  readonly onDidChangeFile = this.changes.event;

  constructor(private readonly client: () => Pick<Cli, "status"> = configuredCli) {}

  async open(notebook: string): Promise<vscode.NotebookEditor> {
    const request = ++this.nextRequest;
    const data = await this.client().status({ notebook }, { previews: true });
    const file = vscode.Uri.file(data.path);
    const uri = file.with({
      scheme,
      path: file.path.replace(/\.tb$/, "") + suffix,
      query: sessionFingerprint(data.id),
    });
    const key = uri.toString();
    const alreadyOpen = vscode.workspace.notebookDocuments.find((document) => document.uri.toString() === key);
    const updated = this.setSnapshot(uri, data, request);
    if (alreadyOpen && updated) {
      this.changes.fire([{ type: vscode.FileChangeType.Changed, uri }]);
    }
    try {
      const document = alreadyOpen ?? await vscode.workspace.openNotebookDocument(uri);
      return await vscode.window.showNotebookDocument(document);
    } catch (error) {
      if (!vscode.workspace.notebookDocuments.some((document) => document.uri.toString() === key)) {
        this.close(uri);
      }
      throw error;
    }
  }

  dispose(): void {
    this.changes.dispose();
  }

  close(uri: vscode.Uri): void {
    this.opened.delete(uri.toString());
  }

  async refresh(uri: vscode.Uri): Promise<void> {
    const key = uri.toString();
    const current = this.liveFile(uri);
    const request = ++this.nextRequest;
    const data = await this.client().status({ session: current.session }, { previews: true });
    if (this.opened.get(key) === current && this.setSnapshot(uri, data, request)) {
      this.changes.fire([{ type: vscode.FileChangeType.Changed, uri }]);
    }
  }

  watch(): vscode.Disposable {
    return new vscode.Disposable(() => {});
  }

  stat(uri: vscode.Uri): vscode.FileStat {
    this.validateUri(uri);
    const file = this.opened.get(uri.toString());
    return { type: vscode.FileType.File, ctime: 0, mtime: file?.modified ?? 0, size: file?.content.byteLength ?? 0 };
  }

  async readFile(uri: vscode.Uri): Promise<Uint8Array> {
    this.validateUri(uri);
    const existing = this.opened.get(uri.toString());
    if (existing) {
      return existing.content;
    }
    const notebook = uri.with({ scheme: "file", path: uri.path.slice(0, -suffix.length) + ".tb", query: "" }).fsPath;
    const request = ++this.nextRequest;
    const data = await this.client().status({ notebook }, { previews: true });
    return (this.setSnapshot(uri, data, request) ?? this.liveFile(uri)).content;
  }

  session(uri: vscode.Uri): string {
    return this.liveFile(uri).session;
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

  private validateUri(uri: vscode.Uri): void {
    if (uri.scheme !== scheme || !uri.path.endsWith(suffix) || !/^[a-f0-9]{64}$/.test(uri.query)) {
      throw vscode.FileSystemError.FileNotFound(uri);
    }
  }

  private setSnapshot(uri: vscode.Uri, data: NotebookMetadata, request: number): LiveFile | undefined {
    if (sessionFingerprint(data.id) !== uri.query) {
      throw new CliError("The Python session ended. Open the Live Notebook again.", "session_unavailable");
    }
    const key = uri.toString();
    const current = this.opened.get(key);
    if (current && current.appliedRequest >= request) {
      return;
    }
    const content = Buffer.from(JSON.stringify(data));
    if (current) {
      current.content = content;
      current.modified = Math.max(Date.now(), current.modified + 1);
      current.appliedRequest = request;
      return current;
    }
    const file = {
      session: data.id,
      content,
      modified: Date.now(),
      appliedRequest: request,
    };
    this.opened.set(key, file);
    return file;
  }

  private liveFile(uri: vscode.Uri): LiveFile {
    const file = this.opened.get(uri.toString());
    if (!file) {
      throw new CliError("Open the Live Notebook again before using this cell.", "session_unavailable");
    }
    return file;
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
  if (output.type === "stdout" || (output.type === "stream" && output.name === "stdout")) {
    return new vscode.NotebookCellOutput([vscode.NotebookCellOutputItem.stdout(text)]);
  }
  if (output.type === "stderr" || output.type === "error" || (output.type === "stream" && output.name === "stderr")) {
    return new vscode.NotebookCellOutput([
      vscode.NotebookCellOutputItem.stderr(output.traceback?.join("") || text),
    ]);
  }
  return new vscode.NotebookCellOutput([vscode.NotebookCellOutputItem.text(text)]);
}

function renderPreview(items: OutputPreview[], count: number): vscode.NotebookCellOutput[] {
  const outputs = items.map((item) => item.kind === "complete"
    ? renderOutput(item.output)
    : resultNotice([item.text, "Open Turbobook to view the full output."].filter(Boolean).join("\n")));
  if (count > items.length) {
    const shown = items.length ? `Showing ${items.length} of ${count} outputs.` : "Output preview limit reached.";
    outputs.push(resultNotice(`${shown} Open Turbobook to view all outputs.`));
  }
  return outputs;
}

const serializer: vscode.NotebookSerializer = {
  deserializeNotebook(content) {
    const data = notebookMetadata.parse(JSON.parse(new TextDecoder().decode(content)));
    return new vscode.NotebookData(data.cells.map((cell) => {
      const code = new vscode.NotebookCellData(vscode.NotebookCellKind.Code, cell.source, "python");
      code.metadata = { id: cell.id, revision: cell.revision, sourceDigest: sourceDigest(cell.source) };
      code.outputs = renderPreview(cell.preview ?? [], cell.outputs.count);
      return code;
    }));
  },
  serializeNotebook() {
    throw vscode.FileSystemError.NoPermissions("Save the notebook in Turbobook.");
  },
};

const outcomeLabel = {
  succeeded: "Run completed.",
  failed: "Run failed.",
  interrupted: "Run interrupted.",
  canceled: "Run canceled.",
  unknown: "The run outcome is unknown.",
};

function pauseLabel(reason: string): string {
  switch (reason) {
    case "source_changed":
      return "Queue paused. A cell changed. Review it in Turbobook.";
    case "run_failed":
      return "Queue paused after a failed run. Open Turbobook to resume.";
    case "worker_lost":
      return "Queue paused. Python stopped.";
    default:
      return "Queue paused. Open Turbobook for details.";
  }
}

async function executeCell(
  cell: vscode.NotebookCell,
  controller: vscode.NotebookController,
  files: SessionFiles,
): Promise<void> {
  const identity = cellMetadata.safeParse(cell.metadata);
  if (!identity.success) {
    throw new CliError("New cells cannot run from VS Code yet. Add the cell in Turbobook.", "other");
  }
  if (identity.data.sourceDigest !== sourceDigest(cell.document.getText())) {
    throw new CliError("This cell differs from the live notebook. Refresh before running it.", "source_changed");
  }
  const session = files.session(cell.notebook.uri);
  const execution = controller.createNotebookCellExecution(cell);
  execution.start(Date.now());
  let succeeded = false;
  try {
    const cli = configuredCli();
    const { run, pause } = await cli.run(session, identity.data);
    succeeded = run.outcome === "succeeded";
    const status = pause ? pauseLabel(pause.reason) : run.outcome ? outcomeLabel[run.outcome] : "Run queued.";
    vscode.window.setStatusBarMessage(`Turbobook: ${status}`, 6500);
    const preview = run.outputs.count > 0 ? await cli.preview(session, run.id) : { count: 0, outputs: [] };
    const outputs = renderPreview(preview.outputs, preview.count);
    await execution.replaceOutput(outputs);
  } finally {
    execution.end(succeeded, Date.now());
  }
}

export function activate(context: vscode.ExtensionContext): void {
  const files = new SessionFiles();
  const diagnostics = vscode.window.createOutputChannel("Turbobook");
  const controller = vscode.notebooks.createNotebookController("live-session", notebookType, "Turbobook Live Notebook");
  const reportError = (error: unknown): string => {
    if (error instanceof CliError) {
      if (error.cause !== undefined) {
        diagnostics.appendLine(inspect(error.cause));
      }
      return error.message;
    }
    diagnostics.appendLine(inspect(error));
    return "Turbobook could not complete the request. See the Turbobook Output panel for details.";
  };
  const refresh = async (uri: vscode.Uri) => {
    try {
      await files.refresh(uri);
    } catch (error) {
      void vscode.window.showErrorMessage(reportError(error));
    }
  };
  controller.supportedLanguages = ["python"];
  controller.executeHandler = async (cells, notebook) => {
    const [cell] = cells;
    if (notebook.uri.scheme !== scheme || !cell || cells.length !== 1) {
      void vscode.window.showErrorMessage("Run one existing cell in a Turbobook Live Notebook.");
      return;
    }
    try {
      await executeCell(cell, controller, files);
    } catch (error) {
      const message = reportError(error);
      if (error instanceof CliError && (error.kind === "source_changed" || error.kind === "cell_missing")) {
        const target = notebook.uri;
        void vscode.window.showErrorMessage(message, "Refresh").then((choice) => {
          if (choice === "Refresh" && !notebook.isClosed) {
            return refresh(target);
          }
        });
      } else {
        void vscode.window.showErrorMessage(message);
      }
    }
  };

  context.subscriptions.push(
    files,
    diagnostics,
    controller,
    vscode.workspace.registerFileSystemProvider(scheme, files, { isReadonly: true, isCaseSensitive: true }),
    vscode.workspace.registerNotebookSerializer(notebookType, serializer, { transientOutputs: true }),
    vscode.workspace.onDidCloseNotebookDocument((document) => {
      if (document.uri.scheme === scheme) {
        files.close(document.uri);
      }
    }),
    vscode.commands.registerCommand("turbobook.openSession", async (argument: unknown) => {
      try {
        const notebook = argument ?? (await vscode.window.showOpenDialog({
          title: "Open a Turbobook Live Notebook",
          filters: { "Turbobook notebook": ["tb"] },
          canSelectMany: false,
        }))?.[0]?.fsPath;
        if (notebook === undefined) {
          return;
        }
        if (typeof notebook !== "string" || !isAbsolute(notebook) || !notebook.endsWith(".tb")) {
          throw new CliError("Select an absolute .tb notebook path.", "other");
        }
        return await files.open(notebook);
      } catch (error) {
        void vscode.window.showErrorMessage(reportError(error));
      }
    }),
    vscode.commands.registerCommand("turbobook.refreshSession", () => {
      const uri = vscode.window.activeNotebookEditor?.notebook.uri;
      if (uri?.scheme === scheme) {
        return refresh(uri);
      } else {
        void vscode.window.showErrorMessage("Open a Turbobook Live Notebook first.");
      }
    }),
  );
}
