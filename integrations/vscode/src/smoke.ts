import { strict as assert } from "node:assert";
import { execFile } from "node:child_process";
import { readFile, writeFile } from "node:fs/promises";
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

function required(name: string): string {
  const value = process.env[name];
  assert.ok(value, `Set ${name} for the extension host smoke test.`);
  return value;
}

async function readRuns(executable: string, session: string) {
  const { stdout } = await promisify(execFile)(executable, ["--session", session, "run", "list"]);
  return runs.parse(JSON.parse(stdout)).data;
}

export async function run(): Promise<void> {
  const notebook = required("TURBOBOOK_TEST_NOTEBOOK");
  const cellId = required("TURBOBOOK_TEST_CELL_ID");
  const executable = required("TURBOBOOK_TEST_BINARY");
  const proof = required("TURBOBOOK_TEST_PROOF");
  const original = await readFile(notebook);
  const session = await new Cli(executable).status({ notebook });
  const before = await readRuns(executable, session.id);

  await vscode.workspace.getConfiguration("turbobook").update(
    "executable", executable, vscode.ConfigurationTarget.Global,
  );
  await vscode.commands.executeCommand("turbobook.openSession", notebook);
  const editor = vscode.window.activeNotebookEditor;
  assert.ok(editor);
  assert.equal(editor.notebook.uri.scheme, "turbobook");
  assert.equal(editor.notebook.uri.query, session.id);
  assert.equal(editor.notebook.notebookType, "turbobook-session");
  assert.equal(vscode.workspace.fs.isWritableFileSystem(editor.notebook.uri.scheme), false);
  const cell = editor.notebook.getCells().find((candidate) => candidate.metadata.id === cellId);
  assert.ok(cell);
  assert.equal(cell.document.getText(), "x += 1\nx");
  const identity = cellIdentity.parse(cell.metadata);
  const selected = await vscode.commands.executeCommand("notebook.selectKernel", {
    extension: "fntune.turbobook-session",
    id: "live-session",
  });
  assert.equal(selected, true);
  await vscode.commands.executeCommand("notebook.cell.execute", { start: cell.index, end: cell.index + 1 }, editor.notebook.uri);

  const outputs = cell.outputs.flatMap(({ items }) => items.map((item) => new TextDecoder().decode(item.data)));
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
  assert.deepEqual(await readFile(notebook), original);
  await writeFile(proof, JSON.stringify({
    vscodeVersion: vscode.version,
    notebook: editor.notebook.uri.toString(),
    session: session.id,
    readOnly: true,
    diskUnchanged: true,
    outputs,
    run: record,
  }, null, 2) + "\n");
}
