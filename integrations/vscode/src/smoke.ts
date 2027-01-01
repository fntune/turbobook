import { strict as assert } from "node:assert";
import { execFile, execFileSync } from "node:child_process";
import { readFile, writeFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { promisify } from "node:util";
import * as vscode from "vscode";
import { z } from "zod";
import { cellIdentity, Cli } from "./cli";

const runs = z.object({
  version: z.literal(1),
  type: z.literal("runs"),
  data: z.array(z.object({
    id: z.string(),
    cell: z.string().nullable(),
    revision: z.number().int().positive().nullable(),
    source: z.string(),
    actor: z.string(),
    outcome: z.string().nullable(),
  })),
});

const savedNotebook = z.object({
  cells: z.array(z.object({
    id: z.string(),
    source: z.string(),
    meta: z.object({ turbobook_source_revision: z.number().int().positive().optional() }),
  })),
});

async function verifySavedCell(path: string, cell: vscode.NotebookCell): Promise<Buffer> {
  const bytes = await readFile(path);
  const identity = cellIdentity.parse(cell.metadata);
  const saved = savedNotebook.parse(JSON.parse(bytes.toString("utf8")));
  const stored = saved.cells.find(({ id }) => id === identity.id);
  assert.ok(stored);
  assert.equal(stored.source, cell.document.getText());
  // A cell without a recorded edit is at its initial revision.
  assert.equal(stored.meta.turbobook_source_revision ?? 1, identity.revision);
  return bytes;
}

function required(name: string): string {
  const value = process.env[name];
  assert.ok(value, `Set ${name} for the extension host smoke test.`);
  return value;
}

async function readRuns(executable: string, session: string) {
  const { stdout } = await promisify(execFile)(executable, ["--session", session, "run", "list"]);
  return runs.parse(JSON.parse(stdout)).data;
}

function cellOutput(cell: vscode.NotebookCell): string[] {
  return cell.outputs.flatMap(({ items }) => items.map((item) => new TextDecoder().decode(item.data)));
}

async function runCell(cell: vscode.NotebookCell): Promise<void> {
  await vscode.commands.executeCommand(
    "notebook.cell.execute", { start: cell.index, end: cell.index + 1 }, cell.notebook.uri,
  );
}

async function waitForSource(
  document: vscode.NotebookDocument, cellId: string, source: string, action: () => Promise<void>,
): Promise<void> {
  let subscription: vscode.Disposable | undefined;
  let timeout: NodeJS.Timeout | undefined;
  const changed = new Promise<void>((resolve, reject) => {
    subscription = vscode.workspace.onDidChangeNotebookDocument(({ notebook }) => {
      if (notebook === document && notebook.getCells().some((cell) =>
        cell.metadata.id === cellId && cell.document.getText() === source
      )) {
        resolve();
      }
    });
    timeout = setTimeout(() => reject(new Error("Refresh did not reload the target notebook.")), 30000);
  });
  try {
    await Promise.all([action(), changed]);
  } finally {
    subscription?.dispose();
    clearTimeout(timeout);
  }
}

export async function run(): Promise<void> {
  const notebook = required("TURBOBOOK_TEST_NOTEBOOK");
  const cellId = required("TURBOBOOK_TEST_CELL_ID");
  const executable = required("TURBOBOOK_TEST_BINARY");
  const proof = required("TURBOBOOK_TEST_PROOF");
  const python = process.env.TURBOBOOK_TEST_PYTHON;
  const savedCellId = process.env.TURBOBOOK_TEST_SAVED_CELL_ID;
  const session = await new Cli(executable).status({ notebook });
  const before = await readRuns(executable, session.id);

  await vscode.workspace.getConfiguration("turbobook").update(
    "executable", executable, vscode.ConfigurationTarget.Global,
  );
  await vscode.commands.executeCommand("turbobook.openSession", notebook);
  const editor = vscode.window.activeNotebookEditor;
  assert.ok(editor);
  assert.equal(editor.notebook.uri.scheme, "turbobook");
  assert.match(editor.notebook.uri.query, /^[a-f0-9]{64}$/);
  assert.doesNotMatch(editor.notebook.uri.toString(), new RegExp(session.id));
  assert.equal(editor.notebook.notebookType, "turbobook-session");
  assert.equal(vscode.workspace.fs.isWritableFileSystem(editor.notebook.uri.scheme), false);
  if (savedCellId) {
    const saved = editor.notebook.getCells().find((candidate) => candidate.metadata.id === savedCellId);
    assert.ok(saved);
    assert.deepEqual(cellOutput(saved), ["Saved preview from disk"]);
  }
  const cell = editor.notebook.getCells().find((candidate) => candidate.metadata.id === cellId);
  assert.ok(cell);
  assert.equal(cell.document.getText(), "x += 1\nx");
  const identity = cellIdentity.parse(cell.metadata);
  const selected = await vscode.commands.executeCommand("notebook.selectKernel", {
    extension: "fntune.turbobook-session",
    id: "live-session",
  });
  assert.equal(selected, true);
  await runCell(cell);

  const outputs = cellOutput(cell);
  assert.deepEqual(outputs, ["42"]);
  assert.equal(cell.executionSummary?.success, true);
  assert.equal(editor.notebook.isDirty, false);

  const after = await readRuns(executable, session.id);
  const previousIds = new Set(before.map(({ id }) => id));
  const added = after.filter(({ id }) => !previousIds.has(id));
  assert.equal(added.length, 1);
  const [record] = added;
  assert.ok(record);
  assert.equal(record.cell, cellId);
  assert.equal(record.revision, identity.revision);
  assert.equal(record.source, cell.document.getText());
  assert.equal(record.actor, "vscode");
  assert.equal(record.outcome, "succeeded");
  const firstSave = await verifySavedCell(notebook, cell);
  if (python) {
    const command = (args: string[], input?: string) => execFileSync(executable, args, { input });
    const updated = "x + 20";
    command([
      "--session", session.id, "cell", "edit", cellId, "--revision", String(identity.revision), "--stdin",
    ], updated);
    await runCell(cell);
    assert.deepEqual(await readRuns(executable, session.id), after);
    assert.deepEqual(cellOutput(cell), ["42"]);
    assert.deepEqual(await readFile(notebook), firstSave);
    await waitForSource(editor.notebook, cellId, updated, async () => {
      if (process.env.TURBOBOOK_TEST_INTERACTIVE_REFRESH === "1") {
        const other = join(dirname(notebook), "other.tb");
        command(["session", "start", other, "--python", python, "--metadata"]);
        await vscode.commands.executeCommand("turbobook.openSession", other);
        assert.notEqual(vscode.window.activeNotebookEditor?.notebook, editor.notebook);
        await writeFile(proof + ".ready", "Click Refresh on the stale-cell notification.\n");
      } else {
        await vscode.commands.executeCommand("turbobook.refreshSession");
      }
    });
    const fresh = editor.notebook.getCells().find((candidate) => candidate.metadata.id === cellId);
    assert.ok(fresh);
    assert.equal(fresh.document.getText(), updated);
    assert.deepEqual(await readRuns(executable, session.id), after);
    await vscode.window.showNotebookDocument(editor.notebook);
    await runCell(fresh);
    assert.deepEqual(cellOutput(fresh), ["62"]);
    const secondSave = await verifySavedCell(notebook, fresh);

    command(["--session", session.id, "session", "stop", "--force"]);
    command(["session", "start", notebook, "--python", python, "--metadata"]);
    const replacement = await new Cli(executable).status({ notebook });
    assert.notEqual(replacement.id, session.id);
    const reloaded = replacement.cells.find(({ id }) => id === cellId);
    assert.ok(reloaded);
    assert.equal(reloaded.source, updated);
    assert.equal(reloaded.revision, cellIdentity.parse(fresh.metadata).revision);
    await runCell(fresh);
    assert.deepEqual(await readRuns(executable, replacement.id), []);
    await vscode.commands.executeCommand("turbobook.openSession", notebook);
    assert.notEqual(vscode.window.activeNotebookEditor?.notebook.uri.toString(), editor.notebook.uri.toString());
    assert.deepEqual(await readFile(notebook), secondSave);
  }
  await writeFile(proof, JSON.stringify({
    vscodeVersion: vscode.version,
    notebook: editor.notebook.uri.toString(),
    session: session.id,
    readOnly: true,
    savedRevisionVerified: true,
    outputs,
    run: record,
    refreshOrdering: true,
    ...(savedCellId ? { savedPreview: true } : {}),
    ...(python ? { staleRunRejected: true, refreshed: true, restartIsolated: true } : {}),
  }, null, 2) + "\n");
}
