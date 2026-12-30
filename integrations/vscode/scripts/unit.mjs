import { strict as assert } from "node:assert";
import { createHash } from "node:crypto";
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import Module from "node:module";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const statusMessages = [];

class MockUri {
  constructor({ scheme = "file", path = "", query = "", fragment = "" }) {
    this.scheme = scheme;
    this.path = path;
    this.query = query;
    this.fragment = fragment;
  }

  get fsPath() {
    return this.path;
  }

  with(change) {
    return new MockUri({
      scheme: change.scheme ?? this.scheme,
      path: change.path ?? this.path,
      query: change.query ?? this.query,
      fragment: change.fragment ?? this.fragment,
    });
  }

  toString() {
    const q = this.query ? `?${this.query}` : "";
    const f = this.fragment ? `#${this.fragment}` : "";
    return `${this.scheme}://${this.path}${q}${f}`;
  }

  static file(path) {
    return new MockUri({ scheme: "file", path });
  }
}

class MockDisposable {
  constructor(cb) {
    this.cb = cb;
  }
  dispose() {
    this.cb?.();
  }
}

class MockEventEmitter {
  constructor() {
    this.listeners = new Set();
    this.event = (listener) => {
      this.listeners.add(listener);
      return new MockDisposable(() => this.listeners.delete(listener));
    };
  }
  fire(value) {
    for (const listener of this.listeners) {
      listener(value);
    }
  }
  dispose() {
    this.listeners.clear();
  }
}

class MockOutputItem {
  constructor(data, mime) {
    this.data = data;
    this.mime = mime;
  }
  static text(value) {
    return new MockOutputItem(Buffer.from(value), "text/plain");
  }
  static stdout(value) {
    return new MockOutputItem(Buffer.from(value), "application/vnd.code.notebook.stdout");
  }
  static stderr(value) {
    return new MockOutputItem(Buffer.from(value), "application/vnd.code.notebook.stderr");
  }
}

class MockOutput {
  constructor(items) {
    this.items = items;
  }
}

const vscodeMock = {
  Uri: MockUri,
  Disposable: MockDisposable,
  EventEmitter: MockEventEmitter,
  FileType: { File: 1 },
  FileChangeType: { Changed: 1 },
  FileSystemError: {
    FileNotFound: (uri) => Object.assign(new Error(`FileNotFound: ${uri}`), { code: "FileNotFound" }),
    NoPermissions: (msg) => Object.assign(new Error(msg ?? "NoPermissions"), { code: "NoPermissions" }),
  },
  NotebookCellKind: { Markup: 1, Code: 2 },
  NotebookCellOutput: MockOutput,
  NotebookCellOutputItem: MockOutputItem,
  NotebookCellData: class {
    constructor(kind, value, languageId) {
      this.kind = kind;
      this.value = value;
      this.languageId = languageId;
    }
  },
  NotebookData: class {
    constructor(cells) {
      this.cells = cells;
    }
  },
  window: {
    setStatusBarMessage: (msg) => {
      statusMessages.push(msg);
      return new MockDisposable(() => {});
    },
  },
  workspace: {
    notebookDocuments: [],
  },
};

const origLoad = Module._load;
Module._load = function (request, parent, isMain) {
  if (request === "vscode") {
    return vscodeMock;
  }
  return origLoad.apply(this, arguments);
};

const require = Module.createRequire(import.meta.url);
const ext = require(resolve("dist/extension.js"));
const {
  Cli,
  CliError,
  SessionFiles,
  executeCell,
  sessionUriForNotebook,
  notebookPathCandidatesFromSessionUri,
  notebookPathFromSessionUri,
} = ext;

const sha256 = (text) => createHash("sha256").update(text).digest("hex");

function makeCell(uri, { id = "cell-1", revision = 3, source = "x = 1" } = {}) {
  return {
    kind: vscodeMock.NotebookCellKind.Code,
    metadata: {
      id,
      revision,
      type: "code",
      sourceDigest: sha256(source),
    },
    document: { getText: () => source },
    notebook: { uri },
  };
}

function makeController() {
  const execs = [];
  const controller = {
    createNotebookCellExecution: () => {
      const listeners = [];
      const exec = {
        started: false,
        ended: false,
        succeeded: undefined,
        outputs: null,
        token: {
          isCancellationRequested: false,
          onCancellationRequested: (listener) => {
            listeners.push(listener);
            return new MockDisposable(() => {
              const ix = listeners.indexOf(listener);
              if (ix >= 0) listeners.splice(ix, 1);
            });
          },
        },
        start: () => {
          exec.started = true;
        },
        end: (success) => {
          exec.ended = true;
          exec.succeeded = success;
        },
        replaceOutput: async (outputs) => {
          exec.outputs = outputs;
        },
        triggerCancel: () => {
          exec.token.isCancellationRequested = true;
          for (const listener of [...listeners]) {
            listener();
          }
        },
      };
      execs.push(exec);
      return exec;
    },
  };
  return { controller, execs };
}

async function testStopFailureKeepsObservingAndAllowsRetry() {
  const sessionId = "a".repeat(32);
  const uri = sessionUriForNotebook(MockUri.file("/tmp/demo.tb"), sessionId);
  const files = new SessionFiles(() => ({
    status: async () => ({
      id: sessionId,
      path: "/tmp/demo.tb",
      cells: [{ id: "cell-1", type: "code", revision: 3, source: "x = 1", outputs: { count: 0 } }],
    }),
  }));
  await files.readFile(uri);
  const activeRuns = new Map();
  const { controller, execs } = makeController();
  const stopErrors = [];
  let stopAttempts = 0;
  let resolveWait;

  statusMessages.length = 0;
  const runPromise = executeCell(
    makeCell(uri),
    controller,
    files,
    activeRuns,
    () => ({
      submit: async () => ({
        run: { id: "run-live", cell: "cell-1", revision: 3, started: true, outcome: null, outputs: { count: 0 } },
        pause: null,
        requestId: "req-live",
      }),
      wait: () => new Promise((resolve) => {
        resolveWait = resolve;
      }),
      stopRun: async () => {
        stopAttempts += 1;
        if (stopAttempts === 1) {
          throw new CliError("Transient stop failure", "other");
        }
        resolveWait({
          run: { id: "run-live", cell: "cell-1", revision: 3, started: true, outcome: "interrupted", outputs: { count: 0 } },
          pause: null,
        });
      },
      preview: async () => ({ count: 0, outputs: [] }),
    }),
    (err) => stopErrors.push(err),
  );

  await new Promise((r) => setTimeout(r, 15));
  assert.equal(execs.length, 1);
  // First Stop fails: waiter MUST stay active, outputs NOT replaced, run STILL tracked.
  execs[0].triggerCancel();
  await new Promise((r) => setTimeout(r, 15));
  assert.equal(stopAttempts, 1);
  assert.equal(stopErrors.length, 1);
  assert.equal(execs[0].ended, false);
  assert.equal(execs[0].outputs, null);
  assert.equal(activeRuns.get(uri.toString())?.size, 1);
  assert.ok(!statusMessages.some((m) => m.includes("Run interrupted.")));

  // Second Stop succeeds and server confirms interruption.
  const [tracked] = [...activeRuns.get(uri.toString())];
  await tracked.cancel();
  await runPromise;
  assert.equal(stopAttempts, 2);
  assert.equal(execs[0].ended, true);
  assert.equal(execs[0].succeeded, false);
  assert.equal(activeRuns.size, 0);
  assert.ok(statusMessages.some((m) => m.includes("Run interrupted.")));
  files.dispose();
}

async function testPausedQueueCancelDuringSubmitAndTrackingUntilCancelled() {
  const sessionId = "b".repeat(32);
  const uri = sessionUriForNotebook(MockUri.file("/tmp/paused.tb"), sessionId);
  const files = new SessionFiles(() => ({
    status: async () => ({
      id: sessionId,
      path: "/tmp/paused.tb",
      cells: [{ id: "cell-1", type: "code", revision: 3, source: "x = 1", outputs: { count: 0 } }],
    }),
  }));
  await files.readFile(uri);
  const activeRuns = new Map();
  const { controller, execs } = makeController();
  const stopErrors = [];

  // Case A: User clicks Stop while submit() is in flight on a paused queue; stopRun succeeds.
  let resolveSubmitA;
  const stoppedA = [];
  const runA = executeCell(
    makeCell(uri),
    controller,
    files,
    activeRuns,
    () => ({
      submit: () => new Promise((resolve) => {
        resolveSubmitA = resolve;
      }),
      wait: async () => {
        throw new Error("wait should not be called when cancel already confirmed canceled run");
      },
      stopRun: async (session, runId, started) => {
        stoppedA.push({ session, runId, started });
        return {
          run: { id: runId, cell: "cell-1", revision: 3, started: false, outcome: "canceled", outputs: { count: 0 } },
          pause: null,
        };
      },
      preview: async () => ({ count: 0, outputs: [] }),
    }),
    (err) => stopErrors.push(err),
  );
  await new Promise((r) => setTimeout(r, 10));
  execs[0].triggerCancel();
  resolveSubmitA({
    run: { id: "run-paused-a", cell: "cell-1", revision: 3, started: false, outcome: null, outputs: { count: 0 } },
    pause: { id: "pause-1", reason: "run_failed" },
    requestId: "req-a",
  });
  await runA;
  assert.deepEqual(stoppedA, [{ session: sessionId, runId: "run-paused-a", started: false }]);
  assert.equal(activeRuns.size, 0);

  // Case B: Stopped during submit on paused queue, first stopRun FAILS -> stays tracked until retry succeeds.
  let resolveSubmitB;
  let attemptsB = 0;
  const runB = executeCell(
    makeCell(uri),
    controller,
    files,
    activeRuns,
    () => ({
      submit: () => new Promise((resolve) => {
        resolveSubmitB = resolve;
      }),
      wait: async () => {
        throw new Error("wait should not be called while paused");
      },
      stopRun: async () => {
        attemptsB += 1;
        if (attemptsB === 1) {
          throw new CliError("Stop failed transiently", "other");
        }
        return {
          run: { id: "run-paused-b", cell: "cell-1", revision: 3, started: false, outcome: "canceled", outputs: { count: 0 } },
          pause: null,
        };
      },
      preview: async () => ({ count: 0, outputs: [] }),
    }),
    (err) => stopErrors.push(err),
  );
  await new Promise((r) => setTimeout(r, 10));
  execs[1].triggerCancel();
  resolveSubmitB({
    run: { id: "run-paused-b", cell: "cell-1", revision: 3, started: false, outcome: null, outputs: { count: 0 } },
    pause: { id: "pause-1", reason: "run_failed" },
    requestId: "req-b",
  });
  await runB;
  assert.equal(attemptsB, 1);
  assert.equal(stopErrors.length, 1);
  assert.equal(activeRuns.get(uri.toString())?.size, 1);

  // Retrying cancel via interruptHandler tracking clears activeRuns once server confirms.
  const [trackedB] = [...activeRuns.get(uri.toString())];
  await trackedB.cancel();
  assert.equal(attemptsB, 2);
  assert.equal(activeRuns.size, 0);
  files.dispose();
}

async function testRevisionMismatchRefusesOutputs() {
  const sessionId = "c".repeat(32);
  const uri = sessionUriForNotebook(MockUri.file("/tmp/rev.tb"), sessionId);
  const files = new SessionFiles(() => ({
    status: async () => ({
      id: sessionId,
      path: "/tmp/rev.tb",
      cells: [{ id: "cell-1", type: "code", revision: 3, source: "x = 1", outputs: { count: 0 } }],
    }),
  }));
  await files.readFile(uri);
  const activeRuns = new Map();
  const { controller, execs } = makeController();
  let previewCalled = false;

  await assert.rejects(
    executeCell(
      makeCell(uri, { revision: 3 }),
      controller,
      files,
      activeRuns,
      () => ({
        submit: async () => ({
          run: { id: "run-rev", cell: "cell-1", revision: 3, started: false, outcome: null, outputs: { count: 0 } },
          pause: null,
          requestId: "req-rev",
        }),
        wait: async () => ({
          run: { id: "run-rev", cell: "cell-1", revision: 4, started: true, outcome: "succeeded", outputs: { count: 1 } },
          pause: null,
        }),
        stopRun: async () => {},
        preview: async () => {
          previewCalled = true;
          return { count: 1, outputs: [{ kind: "complete", output: { type: "stdout", text: "stale" } }] };
        },
      }),
    ),
    (err) => err instanceof CliError && err.kind === "source_changed",
  );
  assert.equal(previewCalled, false);
  assert.equal(execs[0].outputs, null);
  files.dispose();
}

async function testCliCancelInterruptSchemasAndMetadataWait() {
  const dir = mkdtempSync(join(tmpdir(), "tb-vscode-unit-"));
  const logFile = join(dir, "invocations.jsonl");
  const script = join(dir, "fake-turbobook");
  writeFileSync(
    script,
    `#!/usr/bin/env node
const fs = require("node:fs");
const args = process.argv.slice(2);
fs.appendFileSync(${JSON.stringify(logFile)}, JSON.stringify(args) + "\\n");
const group = args[4];
const op = args[5];
if (group === "run" && op === "cancel") {
  const runId = args[6];
  if (runId === "run-active") {
    process.stdout.write(JSON.stringify({ version: 1, type: "error", data: { code: "conflict", message: "run is not waiting" } }));
    process.exit(2);
  }
  if (runId === "run-bad-status") {
    process.stdout.write(JSON.stringify({
      version: 1,
      type: "run",
      data: { id: runId, cell: "c1", revision: 1, started: true, outcome: "succeeded", outputs: [] }
    }));
    process.exit(0);
  }
  process.stdout.write(JSON.stringify({
    version: 1,
    type: "run",
    data: { id: runId, cell: "c1", revision: 2, started: false, outcome: "canceled", outputs: [] }
  }));
  process.exit(0);
}
if (group === "run" && op === "interrupt") {
  process.stdout.write(JSON.stringify({ version: 1, type: "ok" }));
  process.exit(0);
}
if (group === "cell" && op === "run") {
  const detach = args.includes("--detach");
  const rev = Number(args[args.indexOf("--revision") + 1]);
  const cell = args[args.length - 1];
  const outcome = detach ? null : "succeeded";
  const returnedRev = cell === "changed-cell" && !detach ? rev + 1 : rev;
  process.stdout.write(JSON.stringify({
    version: 1,
    type: "run_state",
    data: {
      run: { id: "run-meta", cell, revision: returnedRev, started: !detach, outcome, outputs: { count: 99 } },
      pause: null
    }
  }));
  process.exit(0);
}
process.exit(4);
`,
  );
  chmodSync(script, 0o700);
  try {
    const cli = new Cli(script);
    const session = "d".repeat(32);

    // P2 #12: `run cancel` returning server's `run` payload validates & returns cancelled RunStateResult.
    const canceled = await cli.stopRun(session, "run-queued", false);
    assert.ok(canceled);
    assert.equal(canceled.run.id, "run-queued");
    assert.equal(canceled.run.outcome, "canceled");

    // `run cancel` with non-canceled status fails validation.
    await assert.rejects(cli.stopRun(session, "run-bad-status", false), /Could not cancel/);

    // `run cancel` returning `run_not_waiting` falls back to `run interrupt` returning `ok`.
    const interrupted = await cli.stopRun(session, "run-active", false);
    assert.equal(interrupted, undefined);

    // P2 #14: submit() + wait() uses idempotent `cell run --metadata` (never `run wait`).
    const submitted = await cli.submit(session, { id: "c1", revision: 5 });
    assert.ok(submitted.requestId);
    const waited = await cli.wait(session, submitted.run.id, {
      expected: { id: "c1", revision: 5 },
      requestId: submitted.requestId,
    });
    assert.equal(waited.run.outcome, "succeeded");
    assert.equal(waited.run.outputs.count, 99);

    const invocations = readFileSync(logFile, "utf8").trim().split("\n").map((l) => JSON.parse(l));
    assert.ok(!invocations.some((args) => args.includes("wait")));
    const cellRuns = invocations.filter((args) => args[4] === "cell" && args[5] === "run");
    assert.equal(cellRuns.length, 2);
    assert.equal(
      cellRuns[0][cellRuns[0].indexOf("--request-id") + 1],
      cellRuns[1][cellRuns[1].indexOf("--request-id") + 1],
    );
    assert.ok(cellRuns[0].includes("--detach"));
    assert.ok(!cellRuns[1].includes("--detach"));
    assert.ok(cellRuns[1].includes("--metadata"));

    // P2 #13: Cli.wait rejects changed source revision.
    const changedSubmit = await cli.submit(session, { id: "changed-cell", revision: 5 });
    await assert.rejects(
      cli.wait(session, changedSubmit.run.id, {
        expected: { id: "changed-cell", revision: 5 },
        requestId: changedSubmit.requestId,
      }),
      (err) => err instanceof CliError && err.kind === "source_changed",
    );
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

async function testLegacyIpynbTbAndTbTbUriReopening() {
  const realId = "e".repeat(32);
  const wrongId = "f".repeat(32);

  // Versioned v2 URIs resolve unambiguously without legacy fallback.
  const v2 = sessionUriForNotebook(MockUri.file("/proj/book.ipynb.tb"), realId);
  assert.equal(v2.fragment, "v2");
  assert.deepEqual(notebookPathCandidatesFromSessionUri(v2), ["/proj/book.ipynb.tb"]);
  assert.equal(notebookPathFromSessionUri(v2), "/proj/book.ipynb.tb");

  // Legacy unversioned URI for `/proj/book.ipynb.tb` encoded as `/proj/book.ipynb.turbobook-session`:
  // even when `/proj/book.ipynb` exists with a DIFFERENT session, fingerprint check falls back to `.ipynb.tb`.
  const legacyIpynbTb = new MockUri({
    scheme: "turbobook",
    path: "/proj/book.ipynb.turbobook-session",
    query: sha256(realId),
  });
  const queried = [];
  const files = new SessionFiles(() => ({
    status: async ({ notebook }) => {
      queried.push(notebook);
      if (notebook === "/proj/book.ipynb") {
        return { id: wrongId, path: notebook, cells: [] };
      }
      if (notebook === "/proj/book.ipynb.tb") {
        return { id: realId, path: notebook, cells: [] };
      }
      throw new CliError("no session", "session_unavailable");
    },
  }));
  const bytes = await files.readFile(legacyIpynbTb);
  assert.deepEqual(queried, ["/proj/book.ipynb", "/proj/book.ipynb.tb"]);
  assert.equal(JSON.parse(Buffer.from(bytes).toString()).path, "/proj/book.ipynb.tb");
  assert.equal(files.session(legacyIpynbTb), realId);

  // Legacy unversioned URI for `/proj/book.tb.tb` falls back cleanly from `/proj/book.tb` to `/proj/book.tb.tb`.
  const legacyTbTb = new MockUri({
    scheme: "turbobook",
    path: "/proj/book.tb.turbobook-session",
    query: sha256(realId),
  });
  const queriedTb = [];
  const filesTb = new SessionFiles(() => ({
    status: async ({ notebook }) => {
      queriedTb.push(notebook);
      if (notebook === "/proj/book.tb.tb") {
        return { id: realId, path: notebook, cells: [] };
      }
      throw new CliError("no session", "session_unavailable");
    },
  }));
  const bytesTb = await filesTb.readFile(legacyTbTb);
  assert.deepEqual(queriedTb, ["/proj/book.tb", "/proj/book.tb.tb"]);
  assert.equal(JSON.parse(Buffer.from(bytesTb).toString()).path, "/proj/book.tb.tb");

  files.dispose();
  filesTb.dispose();
}

await testStopFailureKeepsObservingAndAllowsRetry();
await testPausedQueueCancelDuringSubmitAndTrackingUntilCancelled();
await testRevisionMismatchRefusesOutputs();
await testCliCancelInterruptSchemasAndMetadataWait();
await testLegacyIpynbTbAndTbTbUriReopening();
process.stdout.write("VS Code unit tests passed (all 5 suites).\n");
