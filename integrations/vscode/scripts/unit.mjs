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
  deserializeNotebookMetadata,
  executeCell,
  isSupportedNotebookPath,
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
        return { kind: "interrupt_acknowledged" };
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
          kind: "canceled",
          state: {
            run: { id: runId, cell: "cell-1", revision: 3, started: false, outcome: "canceled", outputs: { count: 0 } },
            pause: null,
          },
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
          kind: "canceled",
          state: {
            run: { id: "run-paused-b", cell: "cell-1", revision: 3, started: false, outcome: "canceled", outputs: { count: 0 } },
            pause: null,
          },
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

  // Case 1: Immediate completion at changed revision rejects with source_changed,
  // refuses outputs, AND removes the completed run from activeRuns tracking.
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
        stopRun: async () => ({ kind: "interrupt_acknowledged" }),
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
  assert.equal(
    activeRuns.get(uri.toString())?.size ?? 0,
    0,
    "completed run at a changed revision must be untracked immediately",
  );
  assert.equal(activeRuns.size, 0);

  // Case 2: Queued on paused queue at rev 3 -> edited to rev 4 -> non-terminal refresh stays
  // tracked -> completed at rev 4 on refresh #1 rejects with source_changed & untracks
  // (tracked === 0) -> refresh #2 performs ZERO redundant run wait calls!
  let waitCalls = 0;
  let completedRev4 = false;
  await executeCell(
    makeCell(uri, { revision: 3 }),
    controller,
    files,
    activeRuns,
    () => ({
      submit: async () => ({
        run: { id: "run-paused-rev", cell: "cell-1", revision: 3, started: false, outcome: null, outputs: { count: 0 } },
        pause: { id: "pause-rev", reason: "run_failed" },
        requestId: "req-paused-rev",
      }),
      wait: async () => {
        waitCalls += 1;
        if (!completedRev4) {
          return {
            run: { id: "run-paused-rev", cell: "cell-1", revision: 4, started: false, outcome: null, outputs: { count: 0 } },
            pause: { id: "pause-rev", reason: "run_failed" },
          };
        }
        return {
          run: { id: "run-paused-rev", cell: "cell-1", revision: 4, started: true, outcome: "succeeded", outputs: { count: 1 } },
          pause: null,
        };
      },
      stopRun: async () => ({ kind: "interrupt_acknowledged" }),
      preview: async () => {
        previewCalled = true;
        return { count: 1, outputs: [{ kind: "complete", output: { type: "stdout", text: "stale" } }] };
      },
    }),
  );
  assert.equal(activeRuns.get(uri.toString())?.size ?? 0, 1);

  const refreshAll = async () => {
    const entries = [...(activeRuns.get(uri.toString()) ?? [])];
    return await Promise.allSettled(entries.map((entry) => entry.refresh()));
  };

  // Non-terminal wait at rev 4 still rejects with source_changed but keeps tracking until terminal.
  const nonTerminal = await refreshAll();
  assert.equal(nonTerminal.length, 1);
  assert.equal(nonTerminal[0].status, "rejected");
  assert.ok(nonTerminal[0].reason instanceof CliError && nonTerminal[0].reason.kind === "source_changed");
  assert.equal(activeRuns.get(uri.toString())?.size ?? 0, 1, "non-terminal run must stay tracked");
  assert.equal(waitCalls, 1);

  // Run now completes at rev 4: refresh #1 rejects with source_changed AND untracks!
  completedRev4 = true;
  const firstCompleted = await refreshAll();
  assert.equal(firstCompleted.length, 1);
  assert.equal(firstCompleted[0].status, "rejected");
  assert.ok(firstCompleted[0].reason instanceof CliError && firstCompleted[0].reason.kind === "source_changed");
  assert.equal(
    activeRuns.get(uri.toString())?.size ?? 0,
    0,
    "completed run at changed revision must leave tracked === 0",
  );
  assert.equal(activeRuns.size, 0);
  assert.equal(waitCalls, 2);
  assert.equal(previewCalled, false);

  // Refresh #2: tracked === 0 and ZERO redundant run wait calls!
  const secondRefresh = await refreshAll();
  assert.equal(secondRefresh.length, 0);
  assert.equal(activeRuns.size, 0);
  assert.equal(waitCalls, 2);

  // Case 3: End-to-end with real Cli wrapper (run wait returning rev 4 terminal outcome).
  const dir = mkdtempSync(join(tmpdir(), "tb-vscode-rev-cli-"));
  const logFile = join(dir, "invocations.jsonl");
  const script = join(dir, "fake-turbobook-rev");
  writeFileSync(
    script,
    `#!/usr/bin/env node
const fs = require("node:fs");
const args = process.argv.slice(2);
fs.appendFileSync(${JSON.stringify(logFile)}, JSON.stringify(args) + "\\n");
const group = args[4];
const op = args[5];
if (group === "cell" && op === "run") {
  process.stdout.write(JSON.stringify({
    version: 1,
    type: "run_state",
    data: {
      run: { id: "run-cli-rev", cell: "cell-1", revision: 3, started: false, outcome: null, outputs: { count: 0 } },
      pause: { id: "p-cli", reason: "run_failed" }
    }
  }));
  process.exit(0);
}
if (group === "run" && op === "wait") {
  process.stdout.write(JSON.stringify({
    version: 1,
    type: "run_state",
    data: {
      run: { id: args[6], cell: "cell-1", revision: 4, started: true, outcome: "succeeded", outputs: { count: 1 } },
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
    const realCli = new Cli(script);
    await executeCell(
      makeCell(uri, { revision: 3 }),
      controller,
      files,
      activeRuns,
      () => realCli,
    );
    assert.equal(activeRuns.get(uri.toString())?.size ?? 0, 1);

    const cliRefresh1 = await refreshAll();
    assert.equal(cliRefresh1.length, 1);
    assert.equal(cliRefresh1[0].status, "rejected");
    assert.ok(cliRefresh1[0].reason instanceof CliError && cliRefresh1[0].reason.kind === "source_changed");
    assert.equal(activeRuns.size, 0, "real Cli completed run at changed revision must leave tracked === 0");

    const cliRefresh2 = await refreshAll();
    assert.equal(cliRefresh2.length, 0);
    assert.equal(activeRuns.size, 0);

    const invocations = readFileSync(logFile, "utf8").trim().split("\n").map((l) => JSON.parse(l));
    const waits = invocations.filter((args) => args[4] === "run" && args[5] === "wait");
    assert.equal(waits.length, 1, "second refresh must perform zero redundant run wait calls");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }

  // Case 4 (P3.2): Start Stop on paused run -> Refresh confirms completion at rev 4 instead of
  // rev 3 (tracked === 0, 1 `run wait`, 1 `source_changed` error) -> delayed Stop response MUST
  // NOT trigger a 2nd `observeOnce` / 2nd `run wait` / 2nd `source_changed` error!
  for (const delayedStopResult of [
    { kind: "already_settled" },
    { kind: "interrupt_acknowledged" },
    {
      kind: "canceled",
      state: {
        run: { id: "run-delayed-stop-rev", cell: "cell-1", revision: 4, started: true, outcome: "canceled", outputs: { count: 0 } },
        pause: null,
      },
    },
  ]) {
    let delayedWaitCalls = 0;
    let sourceChangedErrors = 0;
    let resolveDelayedStop;
    await executeCell(
      makeCell(uri, { revision: 3 }),
      controller,
      files,
      activeRuns,
      () => ({
        submit: async () => ({
          run: { id: "run-delayed-stop-rev", cell: "cell-1", revision: 3, started: false, outcome: null, outputs: { count: 0 } },
          pause: { id: "pause-delayed-stop", reason: "run_failed" },
        }),
        wait: async () => {
          delayedWaitCalls += 1;
          return {
            run: { id: "run-delayed-stop-rev", cell: "cell-1", revision: 4, started: true, outcome: "succeeded", outputs: { count: 1 } },
            pause: null,
          };
        },
        stopRun: () => new Promise((resolve) => {
          resolveDelayedStop = resolve;
        }),
        preview: async () => ({ count: 0, outputs: [] }),
      }),
      (error) => {
        if (error instanceof CliError && error.kind === "source_changed") {
          sourceChangedErrors += 1;
        }
      },
    );
    assert.equal(activeRuns.get(uri.toString())?.size ?? 0, 1);
    const [tracked] = [...activeRuns.get(uri.toString())];

    // Start Stop (delayed in flight).
    const stopPromise = tracked.cancel();
    await new Promise((r) => setTimeout(r, 10));

    // Refresh confirms completion at rev 4 -> rejects once with source_changed and untracks!
    try {
      await tracked.refresh();
      assert.fail("expected source_changed error on refresh");
    } catch (error) {
      assert.ok(error instanceof CliError && error.kind === "source_changed");
      sourceChangedErrors += 1;
    }
    assert.equal(activeRuns.get(uri.toString())?.size ?? 0, 0, "tracked must be 0 after refresh");
    assert.equal(activeRuns.size, 0);
    assert.equal(delayedWaitCalls, 1);
    assert.equal(sourceChangedErrors, 1);

    // Release delayed Stop response -> MUST NOT invoke observeOnce / wait or report source_changed again!
    resolveDelayedStop(delayedStopResult);
    await stopPromise;
    assert.equal(activeRuns.get(uri.toString())?.size ?? 0, 0, "tracked must stay 0 after delayed Stop");
    assert.equal(activeRuns.size, 0);
    assert.equal(
      delayedWaitCalls,
      1,
      `delayed Stop (${delayedStopResult.kind}) must not trigger a 2nd run wait call`,
    );
    assert.equal(
      sourceChangedErrors,
      1,
      `delayed Stop (${delayedStopResult.kind}) must not trigger a 2nd source_changed error`,
    );
  }

  // Case 5 (P3.2a): Stop ack arrives during an active Refresh and joins the SAME in-flight
  // observation wait (and vice versa: Refresh joins Stop's active wait) -> shared rejection
  // MUST be reported ONLY ONCE across both callers (never 2 errors)!
  for (const order of ["refresh_first", "stop_first"]) {
    for (const stopAck of [{ kind: "interrupt_acknowledged" }, { kind: "already_settled" }]) {
      let sharedWaitCalls = 0;
      let reportedErrors = 0;
      let resolveSharedWait;
      await executeCell(
        makeCell(uri, { revision: 3 }),
        controller,
        files,
        activeRuns,
        () => ({
          submit: async () => ({
            run: { id: "run-shared-wait", cell: "cell-1", revision: 3, started: false, outcome: null, outputs: { count: 0 } },
            pause: { id: "pause-shared-wait", reason: "run_failed" },
          }),
          wait: () => {
            sharedWaitCalls += 1;
            return new Promise((resolve) => {
              resolveSharedWait = resolve;
            });
          },
          stopRun: async () => stopAck,
          preview: async () => ({ count: 0, outputs: [] }),
        }),
        () => {
          reportedErrors += 1;
        },
      );
      const [tracked] = [...activeRuns.get(uri.toString())];

      let refreshPromise;
      let stopPromise;
      if (order === "refresh_first") {
        refreshPromise = tracked.refresh().catch((err) => {
          assert.ok(err instanceof CliError && err.kind === "source_changed");
          reportedErrors += 1;
        });
        await new Promise((r) => setTimeout(r, 10));
        stopPromise = tracked.cancel();
        await new Promise((r) => setTimeout(r, 10));
      } else {
        stopPromise = tracked.cancel();
        await new Promise((r) => setTimeout(r, 10));
        refreshPromise = tracked.refresh().catch((err) => {
          assert.ok(err instanceof CliError && err.kind === "source_changed");
          reportedErrors += 1;
        });
        await new Promise((r) => setTimeout(r, 10));
      }
      assert.equal(sharedWaitCalls, 1, `shared wait must deduplicate (${order}/${stopAck.kind})`);

      // Complete shared wait at rev 4 -> rejects with source_changed and untracks.
      resolveSharedWait({
        run: { id: "run-shared-wait", cell: "cell-1", revision: 4, started: true, outcome: "succeeded", outputs: { count: 1 } },
        pause: null,
      });
      await Promise.all([refreshPromise, stopPromise]);
      assert.equal(activeRuns.size, 0);
      assert.equal(sharedWaitCalls, 1);
      assert.equal(
        reportedErrors,
        1,
        `overlapping Refresh + Stop (${order}/${stopAck.kind}) must report shared observation error ONCE`,
      );
    }
  }

  // Case 6 (P3.1a): Active execution (`executeCell`) + Stop + Refresh sharing one in-flight
  // observation wait -> shared rejection MUST be reported ONLY ONCE across all callers!
  for (const stopAck of [{ kind: "interrupt_acknowledged" }, { kind: "already_settled" }]) {
    for (const failureKind of ["source_changed", "transient"]) {
      let sharedWaitCalls = 0;
      let reportedErrors = 0;
      let executeErrors = 0;
      let refreshErrors = 0;
      let stopErrors = 0;
      let resolveSharedWait;
      let rejectSharedWait;

      const execPromise = executeCell(
        makeCell(uri, { revision: 3 }),
        controller,
        files,
        activeRuns,
        () => ({
          submit: async () => ({
            run: {
              id: `run-active-overlap-${stopAck.kind}-${failureKind}`,
              cell: "cell-1",
              revision: 3,
              started: true,
              outcome: null,
              outputs: { count: 0 },
            },
            pause: null,
          }),
          wait: () => {
            sharedWaitCalls += 1;
            return new Promise((resolve, reject) => {
              resolveSharedWait = resolve;
              rejectSharedWait = reject;
            });
          },
          stopRun: async () => stopAck,
          preview: async () => ({ count: 0, outputs: [] }),
        }),
        () => {
          stopErrors += 1;
          reportedErrors += 1;
        },
      ).catch((err) => {
        if (failureKind === "source_changed") {
          assert.ok(err instanceof CliError && err.kind === "source_changed");
        } else {
          assert.ok(err instanceof CliError && err.kind === "other");
        }
        executeErrors += 1;
        reportedErrors += 1;
      });

      await new Promise((r) => setTimeout(r, 10));
      assert.equal(activeRuns.get(uri.toString())?.size, 1);
      const [tracked] = [...activeRuns.get(uri.toString())];

      // Overlap Stop + Refresh with the active executeCell observation.
      const stopPromise = tracked.cancel();
      const refreshPromise = tracked.refresh().catch(() => {
        refreshErrors += 1;
        reportedErrors += 1;
        return undefined;
      });
      await new Promise((r) => setTimeout(r, 10));
      assert.equal(
        sharedWaitCalls,
        1,
        `active executeCell + Stop + Refresh must share one wait (${stopAck.kind}/${failureKind})`,
      );

      if (failureKind === "source_changed") {
        resolveSharedWait({
          run: {
            id: `run-active-overlap-${stopAck.kind}-${failureKind}`,
            cell: "cell-1",
            revision: 4,
            started: true,
            outcome: "succeeded",
            outputs: { count: 1 },
          },
          pause: null,
        });
      } else {
        rejectSharedWait(new CliError("Transient wait drop", "other"));
      }

      const [, , refreshResult] = await Promise.all([execPromise, stopPromise, refreshPromise]);
      assert.equal(refreshResult, undefined);
      assert.equal(sharedWaitCalls, 1);
      assert.equal(executeErrors, 1, "executeCell owns reporting the shared wait rejection");
      assert.equal(refreshErrors, 0, "Refresh sharing executeCell's wait must not emit a duplicate error");
      assert.equal(stopErrors, 0, "Stop must not emit a duplicate error");
      assert.equal(
        reportedErrors,
        1,
        `active executeCell + Stop + Refresh (${stopAck.kind}/${failureKind}) must report error ONCE`,
      );
      if (failureKind === "source_changed") {
        assert.equal(activeRuns.size, 0);
      } else {
        assert.equal(activeRuns.get(uri.toString())?.size, 1);
        tracked.detach();
        assert.equal(activeRuns.size, 0);
      }
    }
  }

  // Case 7 (P3.1b): Paused run + Stop + TWO concurrent Refresh requests sharing one in-flight
  // observation wait -> shared rejection MUST be reported ONLY ONCE across all 3 callers!
  for (const order of ["stop_first", "refresh_first", "interleaved"]) {
    for (const stopAck of [{ kind: "interrupt_acknowledged" }, { kind: "already_settled" }]) {
      for (const failureKind of ["source_changed", "run_not_found"]) {
        let sharedWaitCalls = 0;
        let reportedErrors = 0;
        let refresh1Errors = 0;
        let refresh2Errors = 0;
        let stopErrors = 0;
        let resolveSharedWait;
        let rejectSharedWait;

        await executeCell(
          makeCell(uri, { revision: 3 }),
          controller,
          files,
          activeRuns,
          () => ({
            submit: async () => ({
              run: {
                id: `run-paused-2refresh-${order}-${stopAck.kind}-${failureKind}`,
                cell: "cell-1",
                revision: 3,
                started: false,
                outcome: null,
                outputs: { count: 0 },
              },
              pause: { id: "pause-2refresh", reason: "run_failed" },
            }),
            wait: () => {
              sharedWaitCalls += 1;
              return new Promise((resolve, reject) => {
                resolveSharedWait = resolve;
                rejectSharedWait = reject;
              });
            },
            stopRun: async () => stopAck,
            preview: async () => ({ count: 0, outputs: [] }),
          }),
          () => {
            stopErrors += 1;
            reportedErrors += 1;
          },
        );
        const [tracked] = [...activeRuns.get(uri.toString())];

        let stopPromise;
        let refresh1Promise;
        let refresh2Promise;
        const startRefresh1 = () =>
          tracked.refresh().catch((err) => {
            assert.ok(err instanceof CliError && err.kind === failureKind);
            refresh1Errors += 1;
            reportedErrors += 1;
            return undefined;
          });
        const startRefresh2 = () =>
          tracked.refresh().catch((err) => {
            assert.ok(err instanceof CliError && err.kind === failureKind);
            refresh2Errors += 1;
            reportedErrors += 1;
            return undefined;
          });

        if (order === "stop_first") {
          stopPromise = tracked.cancel();
          await new Promise((r) => setTimeout(r, 10));
          refresh1Promise = startRefresh1();
          refresh2Promise = startRefresh2();
        } else if (order === "refresh_first") {
          refresh1Promise = startRefresh1();
          refresh2Promise = startRefresh2();
          await new Promise((r) => setTimeout(r, 10));
          stopPromise = tracked.cancel();
        } else {
          refresh1Promise = startRefresh1();
          await new Promise((r) => setTimeout(r, 10));
          stopPromise = tracked.cancel();
          await new Promise((r) => setTimeout(r, 10));
          refresh2Promise = startRefresh2();
        }
        await new Promise((r) => setTimeout(r, 10));
        assert.equal(
          sharedWaitCalls,
          1,
          `paused Stop + 2 Refreshes must share one wait (${order}/${stopAck.kind}/${failureKind})`,
        );

        if (failureKind === "source_changed") {
          resolveSharedWait({
            run: {
              id: `run-paused-2refresh-${order}-${stopAck.kind}-${failureKind}`,
              cell: "cell-1",
              revision: 4,
              started: true,
              outcome: "succeeded",
              outputs: { count: 1 },
            },
            pause: null,
          });
        } else {
          rejectSharedWait(new CliError("Run expired", "run_not_found"));
        }

        await Promise.all([stopPromise, refresh1Promise, refresh2Promise]);
        assert.equal(activeRuns.size, 0);
        assert.equal(sharedWaitCalls, 1);
        assert.equal(stopErrors, 0, "Stop must not emit a duplicate error when Refreshes are attached");
        assert.equal(
          refresh1Errors + refresh2Errors,
          1,
          "exactly one concurrent Refresh must report the shared wait rejection",
        );
        assert.equal(
          reportedErrors,
          1,
          `paused Stop + 2 Refreshes (${order}/${stopAck.kind}/${failureKind}) must report error ONCE`,
        );
      }
    }
  }

  // Case 8 (P3.1): Paused run at rev 3 + TWO concurrent Refresh calls + ONE Stop call
  // returning a direct confirmed `canceled` run at rev 4 while the shared wait also returns
  // the same canceled run at rev 4 -> MUST report `source_changed` ONLY ONCE in BOTH
  // response orders (`stop_first` and `wait_first`), with 1 wait call and 0 tracked runs!
  for (const responseOrder of ["stop_first", "wait_first"]) {
    let sharedWaitCalls = 0;
    let reportedErrors = 0;
    let refresh1Errors = 0;
    let refresh2Errors = 0;
    let stopErrors = 0;
    let resolveSharedWait;
    let resolveStop;
    const runId = `run-paused-direct-cancel-rev4-${responseOrder}`;

    await executeCell(
      makeCell(uri, { revision: 3 }),
      controller,
      files,
      activeRuns,
      () => ({
        submit: async () => ({
          run: {
            id: runId,
            cell: "cell-1",
            revision: 3,
            started: false,
            outcome: null,
            outputs: { count: 0 },
          },
          pause: { id: "pause-direct-cancel", reason: "run_failed" },
        }),
        wait: () => {
          sharedWaitCalls += 1;
          return new Promise((resolve) => {
            resolveSharedWait = resolve;
          });
        },
        stopRun: () =>
          new Promise((resolve) => {
            resolveStop = resolve;
          }),
        preview: async () => ({ count: 0, outputs: [] }),
      }),
      (err) => {
        assert.ok(err instanceof CliError && err.kind === "source_changed");
        stopErrors += 1;
        reportedErrors += 1;
      },
    );
    const [tracked] = [...activeRuns.get(uri.toString())];

    const refresh1Promise = tracked.refresh().catch((err) => {
      assert.ok(err instanceof CliError && err.kind === "source_changed");
      refresh1Errors += 1;
      reportedErrors += 1;
      return undefined;
    });
    const refresh2Promise = tracked.refresh().catch((err) => {
      assert.ok(err instanceof CliError && err.kind === "source_changed");
      refresh2Errors += 1;
      reportedErrors += 1;
      return undefined;
    });
    const stopPromise = tracked.cancel();
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(sharedWaitCalls, 1, `shared wait must deduplicate (${responseOrder})`);

    const canceledRev4 = {
      run: {
        id: runId,
        cell: "cell-1",
        revision: 4,
        started: false,
        outcome: "canceled",
        outputs: { count: 0 },
      },
      pause: null,
    };

    if (responseOrder === "stop_first") {
      resolveStop({ kind: "canceled", state: canceledRev4 });
      await stopPromise;
      assert.equal(activeRuns.size, 0, "Stop direct cancellation at rev 4 must untrack immediately");
      assert.equal(stopErrors, 1);
      resolveSharedWait(canceledRev4);
      await Promise.all([refresh1Promise, refresh2Promise]);
      assert.equal(refresh1Errors + refresh2Errors, 0, "shared wait must not emit duplicate revision error");
    } else {
      resolveSharedWait(canceledRev4);
      await Promise.all([refresh1Promise, refresh2Promise]);
      assert.equal(activeRuns.size, 0, "shared wait at rev 4 must untrack immediately");
      assert.equal(refresh1Errors + refresh2Errors, 1);
      resolveStop({ kind: "canceled", state: canceledRev4 });
      await stopPromise;
      assert.equal(stopErrors, 0, "late direct Stop cancellation must not emit duplicate revision error");
    }

    assert.equal(sharedWaitCalls, 1);
    assert.equal(
      reportedErrors,
      1,
      `direct Stop cancellation + shared wait at rev 4 (${responseOrder}) must emit exactly 1 error notification`,
    );
    assert.equal(activeRuns.size, 0);
  }

  // Case 9 (P3.1 transient separation): Independent transient transport/network errors MUST
  // still be reported separately from the terminal changed-revision latch!
  {
    let sharedWaitCalls = 0;
    let stopErrors = 0;
    let refreshErrors = 0;
    let resolveStop;
    let rejectSharedWait;
    const runId = "run-paused-direct-cancel-vs-transient-wait";

    await executeCell(
      makeCell(uri, { revision: 3 }),
      controller,
      files,
      activeRuns,
      () => ({
        submit: async () => ({
          run: {
            id: runId,
            cell: "cell-1",
            revision: 3,
            started: false,
            outcome: null,
            outputs: { count: 0 },
          },
          pause: { id: "pause-transient-sep", reason: "run_failed" },
        }),
        wait: () => {
          sharedWaitCalls += 1;
          return new Promise((_, reject) => {
            rejectSharedWait = reject;
          });
        },
        stopRun: () =>
          new Promise((resolve) => {
            resolveStop = resolve;
          }),
        preview: async () => ({ count: 0, outputs: [] }),
      }),
      (err) => {
        assert.ok(err instanceof CliError && err.kind === "source_changed");
        stopErrors += 1;
      },
    );
    const [tracked] = [...activeRuns.get(uri.toString())];

    const refreshPromise = tracked.refresh().catch((err) => {
      assert.ok(err instanceof CliError && err.kind === "other");
      refreshErrors += 1;
      return undefined;
    });
    const stopPromise = tracked.cancel();
    await new Promise((r) => setTimeout(r, 10));

    resolveStop({
      kind: "canceled",
      state: {
        run: {
          id: runId,
          cell: "cell-1",
          revision: 4,
          started: false,
          outcome: "canceled",
          outputs: { count: 0 },
        },
        pause: null,
      },
    });
    await stopPromise;
    assert.equal(stopErrors, 1);
    assert.equal(activeRuns.size, 0);

    // Independent transient network failure on the already-in-flight wait is NOT suppressed.
    rejectSharedWait(new CliError("Socket disconnected", "other"));
    await refreshPromise;
    assert.equal(sharedWaitCalls, 1);
    assert.equal(refreshErrors, 1, "independent transient wait error must still be reported separately");
    assert.equal(activeRuns.size, 0);
  }

  // Case 10 (P3.1): Active non-paused executeCell at rev 3 + Stop returning confirmed rev-4
  // cancellation FIRST + executeCell wait rejecting with an independent connection error ->
  // MUST report BOTH `source_changed` AND the connection error, leaving 0 tracked runs!
  {
    let sharedWaitCalls = 0;
    let stopErrors = 0;
    let executeErrors = 0;
    let resolveStop;
    let rejectSharedWait;
    const runId = "run-active-direct-cancel-vs-conn-err";

    const execPromise = executeCell(
      makeCell(uri, { revision: 3 }),
      controller,
      files,
      activeRuns,
      () => ({
        submit: async () => ({
          run: {
            id: runId,
            cell: "cell-1",
            revision: 3,
            started: true,
            outcome: null,
            outputs: { count: 0 },
          },
          pause: null,
        }),
        wait: () => {
          sharedWaitCalls += 1;
          return new Promise((_, reject) => {
            rejectSharedWait = reject;
          });
        },
        stopRun: () =>
          new Promise((resolve) => {
            resolveStop = resolve;
          }),
        preview: async () => ({ count: 0, outputs: [] }),
      }),
      (err) => {
        assert.ok(err instanceof CliError && err.kind === "source_changed");
        stopErrors += 1;
      },
    ).catch((err) => {
      assert.ok(err instanceof CliError && err.kind === "other");
      executeErrors += 1;
    });

    await new Promise((r) => setTimeout(r, 10));
    assert.equal(activeRuns.get(uri.toString())?.size, 1);
    const [tracked] = [...activeRuns.get(uri.toString())];

    const stopPromise = tracked.cancel();
    await new Promise((r) => setTimeout(r, 10));

    resolveStop({
      kind: "canceled",
      state: {
        run: {
          id: runId,
          cell: "cell-1",
          revision: 4,
          started: true,
          outcome: "canceled",
          outputs: { count: 0 },
        },
        pause: null,
      },
    });
    await stopPromise;
    assert.equal(stopErrors, 1, "Stop must report confirmed rev-4 source_changed error");
    assert.equal(activeRuns.size, 0, "Stop rev-4 cancellation must untrack immediately");

    rejectSharedWait(new CliError("Socket disconnected", "other"));
    await execPromise;
    assert.equal(sharedWaitCalls, 1);
    assert.equal(stopErrors, 1);
    assert.equal(
      executeErrors,
      1,
      "executeCell must still report independent wait connection error separately",
    );
    assert.equal(activeRuns.size, 0);
  }

  // Case 11 (P3.1): Active non-paused executeCell at rev 3 + Stop returning confirmed rev-4
  // cancellation FIRST + executeCell wait resolving with a delayed rev-3 pause response ->
  // MUST report `source_changed` ONCE (both with and without onStopError), never surface a
  // stale pause status bar, and leave 0 tracked runs!
  for (const withStopCallback of [true, false]) {
    let sharedWaitCalls = 0;
    let stopErrors = 0;
    let executeErrors = 0;
    let resolveStop;
    let resolveSharedWait;
    const runId = `run-active-direct-cancel-vs-delayed-pause-${withStopCallback}`;
    const statusBefore = statusMessages.length;

    const execPromise = executeCell(
      makeCell(uri, { revision: 3 }),
      controller,
      files,
      activeRuns,
      () => ({
        submit: async () => ({
          run: {
            id: runId,
            cell: "cell-1",
            revision: 3,
            started: false,
            outcome: null,
            outputs: { count: 0 },
          },
          pause: null,
        }),
        wait: () => {
          sharedWaitCalls += 1;
          return new Promise((resolve) => {
            resolveSharedWait = resolve;
          });
        },
        stopRun: () =>
          new Promise((resolve) => {
            resolveStop = resolve;
          }),
        preview: async () => {
          previewCalled = true;
          return { count: 1, outputs: [{ kind: "complete", output: { type: "stdout", text: "stale" } }] };
        },
      }),
      withStopCallback
        ? (err) => {
            assert.ok(err instanceof CliError && err.kind === "source_changed");
            stopErrors += 1;
          }
        : undefined,
    ).catch((err) => {
      assert.ok(err instanceof CliError && err.kind === "source_changed");
      executeErrors += 1;
    });

    await new Promise((r) => setTimeout(r, 10));
    assert.equal(activeRuns.get(uri.toString())?.size, 1);
    const [tracked] = [...activeRuns.get(uri.toString())];

    const stopPromise = tracked.cancel();
    await new Promise((r) => setTimeout(r, 10));

    resolveStop({
      kind: "canceled",
      state: {
        run: {
          id: runId,
          cell: "cell-1",
          revision: 4,
          started: false,
          outcome: "canceled",
          outputs: { count: 0 },
        },
        pause: null,
      },
    });
    await stopPromise;
    assert.equal(activeRuns.size, 0);

    // Delayed rev-3 pause response arrives after Stop already confirmed rev-4 cancellation.
    resolveSharedWait({
      run: {
        id: runId,
        cell: "cell-1",
        revision: 3,
        started: false,
        outcome: null,
        outputs: { count: 0 },
      },
      pause: { id: "pause-stale-rev3", reason: "run_failed" },
    });
    await execPromise;
    assert.equal(sharedWaitCalls, 1);
    assert.equal(
      stopErrors + executeErrors,
      1,
      `delayed rev-3 pause after Stop rev-4 cancel (withStopCallback=${withStopCallback}) must report source_changed ONCE`,
    );
    assert.equal(stopErrors, withStopCallback ? 1 : 0);
    assert.equal(executeErrors, withStopCallback ? 0 : 1);
    assert.equal(previewCalled, false);
    assert.ok(
      !statusMessages.slice(statusBefore).some((m) => m.includes("paused")),
      "must not emit stale rev-3 pause status after confirmed rev-4 cancellation",
    );
    assert.equal(activeRuns.size, 0);
  }

  // Case 12 (P3.1): Active non-paused executeCell at rev 3 + Stop returning confirmed rev-4
  // cancellation + executeCell wait ALSO returning rev-4 cancellation -> MUST report
  // `source_changed` ONCE in BOTH response orders (`stop_first` and `wait_first`), 0 tracked runs!
  for (const responseOrder of ["stop_first", "wait_first"]) {
    let sharedWaitCalls = 0;
    let stopErrors = 0;
    let executeErrors = 0;
    let resolveStop;
    let resolveSharedWait;
    const runId = `run-active-direct-cancel-both-rev4-${responseOrder}`;

    const execPromise = executeCell(
      makeCell(uri, { revision: 3 }),
      controller,
      files,
      activeRuns,
      () => ({
        submit: async () => ({
          run: {
            id: runId,
            cell: "cell-1",
            revision: 3,
            started: true,
            outcome: null,
            outputs: { count: 0 },
          },
          pause: null,
        }),
        wait: () => {
          sharedWaitCalls += 1;
          return new Promise((resolve) => {
            resolveSharedWait = resolve;
          });
        },
        stopRun: () =>
          new Promise((resolve) => {
            resolveStop = resolve;
          }),
        preview: async () => ({ count: 0, outputs: [] }),
      }),
      (err) => {
        assert.ok(err instanceof CliError && err.kind === "source_changed");
        stopErrors += 1;
      },
    ).catch((err) => {
      assert.ok(err instanceof CliError && err.kind === "source_changed");
      executeErrors += 1;
    });

    await new Promise((r) => setTimeout(r, 10));
    const [tracked] = [...activeRuns.get(uri.toString())];
    const stopPromise = tracked.cancel();
    await new Promise((r) => setTimeout(r, 10));

    const canceledRev4 = {
      run: {
        id: runId,
        cell: "cell-1",
        revision: 4,
        started: true,
        outcome: "canceled",
        outputs: { count: 0 },
      },
      pause: null,
    };

    if (responseOrder === "stop_first") {
      resolveStop({ kind: "canceled", state: canceledRev4 });
      await stopPromise;
      assert.equal(stopErrors, 1);
      assert.equal(activeRuns.size, 0);
      resolveSharedWait(canceledRev4);
      await execPromise;
      assert.equal(executeErrors, 0, "executeCell must not emit duplicate rev-4 error after Stop reported it");
    } else {
      resolveSharedWait(canceledRev4);
      await new Promise((r) => setTimeout(r, 10));
      resolveStop({ kind: "canceled", state: canceledRev4 });
      await Promise.all([execPromise, stopPromise]);
      assert.equal(executeErrors, 1);
      assert.equal(stopErrors, 0, "late Stop must not emit duplicate rev-4 error after executeCell reported it");
    }

    assert.equal(sharedWaitCalls, 1);
    assert.equal(
      stopErrors + executeErrors,
      1,
      `active executeCell + Stop both observing rev-4 (${responseOrder}) must report source_changed ONCE`,
    );
    assert.equal(activeRuns.size, 0);
  }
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
  if (runId === "run-active" || runId === "run-settled") {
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
  const runId = args[6];
  if (runId === "run-settled") {
    process.stdout.write(JSON.stringify({ version: 1, type: "error", data: { code: "conflict", message: "run is not active" } }));
    process.exit(2);
  }
  process.stdout.write(JSON.stringify({ version: 1, type: "ok" }));
  process.exit(0);
}
if (group === "run" && op === "wait") {
  const runId = args[6];
  if (runId === "run-evicted") {
    process.stdout.write(JSON.stringify({ version: 1, type: "error", data: { code: "not_found", message: "run not found" } }));
    process.exit(2);
  }
  if (runId === "run-rev-changed") {
    process.stdout.write(JSON.stringify({
      version: 1,
      type: "run_state",
      data: {
        run: { id: runId, cell: "changed-cell", revision: 6, started: true, outcome: "succeeded", outputs: { count: 1 } },
        pause: null
      }
    }));
    process.exit(0);
  }
  process.stdout.write(JSON.stringify({
    version: 1,
    type: "run_state",
    data: {
      run: { id: runId, cell: "c1", revision: 5, started: true, outcome: "succeeded", outputs: { count: 99 } },
      pause: null
    }
  }));
  process.exit(0);
}
if (group === "cell" && op === "run") {
  const detach = args.includes("--detach");
  const rev = Number(args[args.indexOf("--revision") + 1]);
  const cell = args[args.length - 1];
  const outcome = detach ? null : "succeeded";
  process.stdout.write(JSON.stringify({
    version: 1,
    type: "run_state",
    data: {
      run: { id: "run-meta", cell, revision: rev, started: !detach, outcome, outputs: { count: 99 } },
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

    // P2 #12: `run cancel` returning server's `run` payload validates & returns canceled StopRunResult.
    const canceled = await cli.stopRun(session, "run-queued", false);
    assert.equal(canceled.kind, "canceled");
    assert.equal(canceled.state.run.id, "run-queued");
    assert.equal(canceled.state.run.outcome, "canceled");

    // `run cancel` with non-canceled status fails validation.
    await assert.rejects(cli.stopRun(session, "run-bad-status", false), /Could not cancel/);

    // `run cancel` returning `run_not_waiting` falls back to `run interrupt` returning `interrupt_acknowledged`
    // (explicitly non-terminal, distinct from confirmed `canceled`).
    const interrupted = await cli.stopRun(session, "run-active", false);
    assert.deepEqual(interrupted, { kind: "interrupt_acknowledged" });

    // `run cancel` + `run interrupt` both returning conflict -> `already_settled` (also non-terminal until wait).
    const settled = await cli.stopRun(session, "run-settled", false);
    assert.deepEqual(settled, { kind: "already_settled" });

    // P1 #2 + Seam #4: Cli.wait MUST call `run wait <runId> --metadata` and NEVER re-invoke `cell run`.
    const submitted = await cli.submit(session, { id: "c1", revision: 5 });
    const waited = await cli.wait(session, submitted.run.id, {
      expected: { id: "c1", revision: 5 },
    });
    assert.equal(waited.run.outcome, "succeeded");
    assert.equal(waited.run.outputs.count, 99);

    const invocations = readFileSync(logFile, "utf8").trim().split("\n").map((l) => JSON.parse(l));
    const cellRuns = invocations.filter((args) => args[4] === "cell" && args[5] === "run");
    const runWaits = invocations.filter((args) => args[4] === "run" && args[5] === "wait");
    assert.equal(cellRuns.length, 1, "Cli.wait must NEVER re-invoke `cell run`");
    assert.ok(cellRuns[0].includes("--detach"));
    assert.equal(runWaits.length, 1);
    assert.deepEqual(runWaits[0].slice(4), ["run", "wait", submitted.run.id, "--metadata"]);

    // Evicted/expired run returns `not_found` cleanly as `run_not_found` with clear message (never re-executes cell).
    await assert.rejects(
      cli.wait(session, "run-evicted", { expected: { id: "c1", revision: 5 } }),
      (err) => err instanceof CliError && err.kind === "run_not_found" && /expired|no longer available/i.test(err.message),
    );
    const cellRunsAfterEvicted = readFileSync(logFile, "utf8")
      .trim()
      .split("\n")
      .map((l) => JSON.parse(l))
      .filter((args) => args[4] === "cell" && args[5] === "run");
    assert.equal(cellRunsAfterEvicted.length, 1, "Evicted run wait must NEVER re-invoke `cell run`");

    // P2 #13: Cli.wait rejects changed source revision.
    await assert.rejects(
      cli.wait(session, "run-rev-changed", { expected: { id: "changed-cell", revision: 5 } }),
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

async function testBothStopAndWaitFailureRetainTrackingForRecoveryAndRetry() {
  const sessionId = "1".repeat(32);
  const uri = sessionUriForNotebook(MockUri.file("/tmp/both-fail.tb"), sessionId);
  const files = new SessionFiles(() => ({
    status: async () => ({
      id: sessionId,
      path: "/tmp/both-fail.tb",
      cells: [{ id: "cell-1", type: "code", revision: 3, source: "x = 1", outputs: { count: 0 } }],
    }),
  }));
  await files.readFile(uri);
  const activeRuns = new Map();
  const { controller, execs } = makeController();
  const stopErrors = [];
  let stopCalls = 0;
  let waitCalls = 0;
  let rejectFirstWait;

  const runPromise = executeCell(
    makeCell(uri),
    controller,
    files,
    activeRuns,
    () => ({
      submit: async () => ({
        run: { id: "run-both-fail", cell: "cell-1", revision: 3, started: true, outcome: null, outputs: { count: 0 } },
        pause: null,
      }),
      wait: async () => {
        waitCalls += 1;
        if (waitCalls === 1) {
          return await new Promise((_, reject) => {
            rejectFirstWait = reject;
          });
        }
        if (waitCalls === 2) {
          throw new CliError("Transient wait failure #2", "other");
        }
        return {
          run: { id: "run-both-fail", cell: "cell-1", revision: 3, started: true, outcome: "interrupted", outputs: { count: 0 } },
          pause: null,
        };
      },
      stopRun: async () => {
        stopCalls += 1;
        if (stopCalls === 1) {
          throw new CliError("Transient stop failure #1", "other");
        }
        return { kind: "interrupt_acknowledged" };
      },
      preview: async () => ({ count: 0, outputs: [] }),
    }),
    (err) => stopErrors.push(err),
  );

  await new Promise((r) => setTimeout(r, 15));
  // Both Stop AND wait fail transiently!
  execs[0].triggerCancel();
  await new Promise((r) => setTimeout(r, 10));
  rejectFirstWait(new CliError("Transient wait failure #1", "other"));
  await assert.rejects(runPromise, /Transient wait failure #1/);

  // Tracking MUST be retained after server acceptance until a confirmed terminal result.
  assert.equal(stopCalls, 1);
  assert.equal(waitCalls, 1);
  assert.equal(stopErrors.length, 1);
  assert.equal(activeRuns.get(uri.toString())?.size, 1);
  const [tracked] = [...activeRuns.get(uri.toString())];
  assert.equal(tracked.runId, "run-both-fail");

  // Retry Stop: returns non-terminal `interrupt_acknowledged`, then recovery wait #2 ALSO fails -> STILL tracked!
  await tracked.cancel();
  assert.equal(stopCalls, 2);
  assert.equal(waitCalls, 2);
  assert.equal(activeRuns.get(uri.toString())?.size, 1);

  // Subsequent observation recovery (refresh) observes terminal `interrupted` -> clears tracking!
  const recovered = await tracked.refresh();
  assert.equal(recovered?.run.outcome, "interrupted");
  assert.equal(waitCalls, 3);
  assert.equal(activeRuns.size, 0);
  files.dispose();
}

async function testPausedRunInterruptAckDoesNotDropTrackingAndResumeObserves() {
  const sessionId = "2".repeat(32);
  const uri = sessionUriForNotebook(MockUri.file("/tmp/paused-ack.tb"), sessionId);
  const files = new SessionFiles(() => ({
    status: async () => ({
      id: sessionId,
      path: "/tmp/paused-ack.tb",
      cells: [{ id: "cell-1", type: "code", revision: 3, source: "x = 1", outputs: { count: 0 } }],
    }),
  }));
  await files.readFile(uri);
  const activeRuns = new Map();
  const { controller } = makeController();
  let waitCalls = 0;
  let resolveInterruptWait;

  // Submit onto a paused queue (no immediate cancel).
  await executeCell(
    makeCell(uri),
    controller,
    files,
    activeRuns,
    () => ({
      submit: async () => ({
        run: { id: "run-paused-resume", cell: "cell-1", revision: 3, started: false, outcome: null, outputs: { count: 0 } },
        pause: { id: "p-1", reason: "run_failed" },
      }),
      wait: () => {
        waitCalls += 1;
        return new Promise((resolve) => {
          resolveInterruptWait = resolve;
        });
      },
      stopRun: async () => ({ kind: "interrupt_acknowledged" }),
      preview: async () => ({ count: 0, outputs: [] }),
    }),
  );
  assert.equal(waitCalls, 0);
  assert.equal(activeRuns.get(uri.toString())?.size, 1);

  // Queue resumed right before user clicked Stop -> server returns non-terminal `interrupt_acknowledged`.
  // Tracking MUST NOT be dropped on interrupt ack; observation MUST resume via `wait` until terminal!
  const [tracked] = [...activeRuns.get(uri.toString())];
  const cancelPromise = tracked.cancel();
  await new Promise((r) => setTimeout(r, 15));
  assert.equal(waitCalls, 1, "interrupt_acknowledged must resume observation via wait");
  assert.equal(
    activeRuns.get(uri.toString())?.size,
    1,
    "tracking MUST NOT be dropped on non-terminal interrupt_acknowledged",
  );

  // Only once server confirms terminal `interrupted` does tracking drop.
  resolveInterruptWait({
    run: { id: "run-paused-resume", cell: "cell-1", revision: 3, started: true, outcome: "interrupted", outputs: { count: 0 } },
    pause: null,
  });
  await cancelPromise;
  assert.equal(activeRuns.size, 0);

  // Also verify a paused run whose queue resumes without Stop observes terminal completion on refresh().
  let resumeWaitCalls = 0;
  await executeCell(
    makeCell(uri),
    controller,
    files,
    activeRuns,
    () => ({
      submit: async () => ({
        run: { id: "run-paused-finish", cell: "cell-1", revision: 3, started: false, outcome: null, outputs: { count: 0 } },
        pause: { id: "p-2", reason: "source_changed" },
      }),
      wait: async () => {
        resumeWaitCalls += 1;
        return {
          run: { id: "run-paused-finish", cell: "cell-1", revision: 3, started: true, outcome: "succeeded", outputs: { count: 1 } },
          pause: null,
        };
      },
      stopRun: async () => ({ kind: "interrupt_acknowledged" }),
      preview: async () => ({ count: 1, outputs: [] }),
    }),
  );
  assert.equal(activeRuns.get(uri.toString())?.size, 1);
  const [pausedTracked] = [...activeRuns.get(uri.toString())];
  const resumedState = await pausedTracked.refresh();
  assert.equal(resumeWaitCalls, 1);
  assert.equal(resumedState?.run.outcome, "succeeded");
  assert.equal(activeRuns.size, 0);
  files.dispose();
}

async function testCloseReopenAndStartRunBNeverLosesTrackingWhenRunACompletes() {
  const sessionId = "3".repeat(32);
  const uri = sessionUriForNotebook(MockUri.file("/tmp/reopen.tb"), sessionId);
  const files = new SessionFiles(() => ({
    status: async () => ({
      id: sessionId,
      path: "/tmp/reopen.tb",
      cells: [{ id: "cell-1", type: "code", revision: 3, source: "x = 1", outputs: { count: 0 } }],
    }),
  }));
  await files.readFile(uri);
  const activeRuns = new Map();
  const { controller } = makeController();
  let resolveWaitA;
  let resolveWaitB;

  const runA = executeCell(
    makeCell(uri),
    controller,
    files,
    activeRuns,
    () => ({
      submit: async () => ({
        run: { id: "run-A", cell: "cell-1", revision: 3, started: true, outcome: null, outputs: { count: 0 } },
        pause: null,
      }),
      wait: () => new Promise((resolve) => { resolveWaitA = resolve; }),
      stopRun: async () => ({ kind: "interrupt_acknowledged" }),
      preview: async () => ({ count: 0, outputs: [] }),
    }),
  );
  await new Promise((r) => setTimeout(r, 10));
  const setA = activeRuns.get(uri.toString());
  assert.equal(setA?.size, 1);

  // User closes the notebook (onDidCloseNotebookDocument deletes the URI key) and reopens it,
  // then starts Run B (which installs a brand-new Set `setB` under the same URI key).
  activeRuns.delete(uri.toString());
  const runB = executeCell(
    makeCell(uri),
    controller,
    files,
    activeRuns,
    () => ({
      submit: async () => ({
        run: { id: "run-B", cell: "cell-1", revision: 3, started: true, outcome: null, outputs: { count: 0 } },
        pause: null,
      }),
      wait: () => new Promise((resolve) => { resolveWaitB = resolve; }),
      stopRun: async () => ({ kind: "interrupt_acknowledged" }),
      preview: async () => ({ count: 0, outputs: [] }),
    }),
  );
  await new Promise((r) => setTimeout(r, 10));
  const setB = activeRuns.get(uri.toString());
  assert.ok(setB && setB !== setA);
  assert.equal(setB.size, 1);

  // Now Run A completes and runs its cleanup: it MUST NOT delete `setB` from `activeRuns`!
  resolveWaitA({
    run: { id: "run-A", cell: "cell-1", revision: 3, started: true, outcome: "succeeded", outputs: { count: 0 } },
    pause: null,
  });
  await runA;
  assert.equal(activeRuns.get(uri.toString()), setB, "Run A completion must NOT delete Run B's tracking Set");
  assert.equal(activeRuns.get(uri.toString())?.size, 1);
  assert.equal([...activeRuns.get(uri.toString())][0].runId, "run-B");

  // Completing Run B clears `setB` cleanly.
  resolveWaitB({
    run: { id: "run-B", cell: "cell-1", revision: 3, started: true, outcome: "succeeded", outputs: { count: 0 } },
    pause: null,
  });
  await runB;
  assert.equal(activeRuns.size, 0);
  files.dispose();
}

async function testOverlappingRefreshOrderingHeadless() {
  const id = "4".repeat(32);
  const path = "/refresh-test.tb";
  const uri = new MockUri({
    scheme: "turbobook",
    path: "/refresh-test.turbobook-session",
    query: sha256(id),
  });
  const pending = [];
  const files = new SessionFiles(() => ({
    status: () => new Promise((resolve, reject) => pending.push({ resolve, reject })),
  }));
  const takeReply = () => {
    const reply = pending.shift();
    assert.ok(reply);
    return reply;
  };
  const metadata = (revision) => ({
    id,
    path,
    cells: [{ id: "cell", type: "code", revision, source: String(revision), outputs: { count: 0 } }],
  });
  const revision = async () =>
    JSON.parse(Buffer.from(await files.readFile(uri)).toString()).cells[0]?.revision;
  const changes = [];
  const subscription = files.onDidChangeFile((events) => changes.push(...events));

  try {
    const initial = files.readFile(uri);
    takeReply().resolve(metadata(1));
    await initial;

    const earlier = files.refresh(uri);
    const earlierReply = takeReply();
    const later = files.refresh(uri);
    const laterReply = takeReply();
    earlierReply.resolve(metadata(2));
    await earlier;
    assert.equal(await revision(), 2);
    laterReply.resolve(metadata(3));
    await later;
    assert.equal(await revision(), 3);

    // Out-of-order reply from an older refresh must NOT overwrite newer metadata.
    const delayed = files.refresh(uri);
    const delayedReply = takeReply();
    const newer = files.refresh(uri);
    takeReply().resolve(metadata(5));
    await newer;
    delayedReply.resolve(metadata(4));
    await delayed;
    assert.equal(await revision(), 5);

    // A failed newer refresh must not block an earlier in-flight refresh from applying.
    const recoverable = files.refresh(uri);
    const recoverableReply = takeReply();
    const failed = files.refresh(uri);
    takeReply().reject(new Error("Could not read current metadata."));
    await assert.rejects(failed, /Could not read current metadata/);
    assert.equal(await revision(), 5);
    recoverableReply.resolve(metadata(6));
    await recoverable;
    assert.equal(await revision(), 6);

    // Refresh racing with close() + reopen readFile() must not overwrite the reopened file.
    const closed = files.refresh(uri);
    const closedReply = takeReply();
    files.close(uri);
    const reopened = files.readFile(uri);
    takeReply().resolve(metadata(7));
    await reopened;
    closedReply.resolve(metadata(8));
    await closed;
    assert.equal(await revision(), 7);
    assert.equal(changes.length, 4);
    assert.ok(changes.every((event) => event.type === vscodeMock.FileChangeType.Changed && event.uri === uri));

    // Verify Markdown/SQL deserialization, notebook path filtering, and markup cell execution refusal.
    const mixed = deserializeNotebookMetadata({
      id,
      path: "/analysis.ipynb",
      cells: [
        { id: "md", type: "markdown", revision: 1, source: "# Title", outputs: { count: 0 } },
        { id: "sql", type: "sql", revision: 2, source: "SELECT 1", outputs: { count: 0 } },
        { id: "py", type: "code", revision: 3, source: "x = 1", outputs: { count: 0 } },
      ],
    });
    assert.equal(mixed.cells[0]?.kind, vscodeMock.NotebookCellKind.Markup);
    assert.equal(mixed.cells[0]?.languageId, "markdown");
    assert.equal(mixed.cells[0]?.metadata?.type, "markdown");
    assert.equal(mixed.cells[1]?.kind, vscodeMock.NotebookCellKind.Code);
    assert.equal(mixed.cells[1]?.languageId, "sql");
    assert.equal(mixed.cells[1]?.metadata?.type, "sql");
    assert.equal(mixed.cells[2]?.kind, vscodeMock.NotebookCellKind.Code);
    assert.equal(mixed.cells[2]?.languageId, "python");
    assert.equal(mixed.cells[2]?.metadata?.type, "code");
    assert.equal(isSupportedNotebookPath("/tmp/demo.tb"), true);
    assert.equal(isSupportedNotebookPath("/tmp/demo.ipynb"), true);
    assert.equal(isSupportedNotebookPath("/tmp/demo.py"), false);
    const { controller } = makeController();
    await assert.rejects(
      executeCell(
        {
          kind: vscodeMock.NotebookCellKind.Markup,
          metadata: { id: "md", revision: 1, type: "markdown", sourceDigest: sha256("# Title") },
          document: { getText: () => "# Title" },
          notebook: { uri },
        },
        controller,
        files,
        new Map(),
      ),
      /Markdown cells cannot be executed/,
    );
  } finally {
    subscription.dispose();
    files.dispose();
  }
}

async function testExpiredRunNotFoundUntrackedAcrossRefreshWhileTransientRetained() {
  const sessionId = "5".repeat(32);
  const uri = sessionUriForNotebook(MockUri.file("/tmp/expired.tb"), sessionId);
  const files = new SessionFiles(() => ({
    status: async () => ({
      id: sessionId,
      path: "/tmp/expired.tb",
      cells: [{ id: "cell-1", type: "code", revision: 3, source: "x = 1", outputs: { count: 0 } }],
    }),
  }));
  await files.readFile(uri);
  const activeRuns = new Map();
  const { controller } = makeController();
  let waitCalls = 0;

  // Submit onto a paused queue so the run stays tracked in `activeRuns`.
  await executeCell(
    makeCell(uri),
    controller,
    files,
    activeRuns,
    () => ({
      submit: async () => ({
        run: { id: "run-will-expire", cell: "cell-1", revision: 3, started: false, outcome: null, outputs: { count: 0 } },
        pause: { id: "p-exp", reason: "run_failed" },
      }),
      wait: async () => {
        waitCalls += 1;
        if (waitCalls === 1) {
          throw new CliError("Transient transport hiccup", "other");
        }
        throw new CliError(
          "This cell run is no longer available in the session (it may have expired). Refresh the Live Notebook to check its status.",
          "run_not_found",
        );
      },
      stopRun: async () => ({ kind: "interrupt_acknowledged" }),
      preview: async () => ({ count: 0, outputs: [] }),
    }),
  );
  assert.equal(activeRuns.get(uri.toString())?.size, 1);

  // Refresh #0: transient transport error MUST retain tracking in activeRuns!
  const [tracked] = [...activeRuns.get(uri.toString())];
  await assert.rejects(
    tracked.refresh(),
    (err) => err instanceof CliError && err.kind === "other",
  );
  assert.equal(activeRuns.get(uri.toString())?.size, 1, "transient error must retain tracking");

  // Refresh #1: server explicitly returns `run_not_found` -> reports expiry ONCE and untracks!
  const refreshAll = async () => {
    const entries = [...(activeRuns.get(uri.toString()) ?? [])];
    return await Promise.allSettled(entries.map((entry) => entry.refresh()));
  };
  const firstRefresh = await refreshAll();
  assert.equal(firstRefresh.length, 1);
  assert.equal(firstRefresh[0].status, "rejected");
  assert.ok(firstRefresh[0].reason instanceof CliError && firstRefresh[0].reason.kind === "run_not_found");
  assert.equal(activeRuns.size, 0, "run_not_found must remove tracked run from activeRuns");
  assert.equal(waitCalls, 2);

  // Refresh #2: 0 retained entries and 0 additional wait calls!
  const secondRefresh = await refreshAll();
  assert.equal(secondRefresh.length, 0);
  assert.equal(activeRuns.size, 0);
  assert.equal(waitCalls, 2);

  // Delayed Stop ack after Refresh already observed run_not_found must not trigger a 2nd wait!
  let expWaitCalls = 0;
  let expStopErrors = 0;
  let resolveExpStop;
  await executeCell(
    makeCell(uri),
    controller,
    files,
    activeRuns,
    () => ({
      submit: async () => ({
        run: { id: "run-exp-stop", cell: "cell-1", revision: 3, started: false, outcome: null, outputs: { count: 0 } },
        pause: { id: "p-exp-stop", reason: "run_failed" },
      }),
      wait: async () => {
        expWaitCalls += 1;
        throw new CliError("Run expired", "run_not_found");
      },
      stopRun: () => new Promise((resolve) => {
        resolveExpStop = resolve;
      }),
      preview: async () => ({ count: 0, outputs: [] }),
    }),
    () => {
      expStopErrors += 1;
    },
  );
  const [expTracked] = [...activeRuns.get(uri.toString())];
  const expStopPromise = expTracked.cancel();
  await new Promise((r) => setTimeout(r, 10));
  await assert.rejects(
    expTracked.refresh(),
    (err) => err instanceof CliError && err.kind === "run_not_found",
  );
  assert.equal(activeRuns.size, 0);
  assert.equal(expWaitCalls, 1);
  resolveExpStop({ kind: "already_settled" });
  await expStopPromise;
  assert.equal(activeRuns.size, 0);
  assert.equal(expWaitCalls, 1, "delayed Stop after run_not_found must not call wait again");
  assert.equal(expStopErrors, 0, "delayed Stop after run_not_found must not emit a duplicate error");

  // Case (P3.2b): Overlapping Refresh + delayed Stop rejecting with expiry (run_not_found) or
  // error after completion/expiry MUST report expiry ONLY ONCE in BOTH completion orders!
  for (const order of ["refresh_expires_first", "stop_expires_first", "refresh_completes_first"]) {
    let overlapWaitCalls = 0;
    let totalErrors = 0;
    let resolveOverlapWait;
    let rejectOverlapWait;
    let rejectOverlapStop;
    await executeCell(
      makeCell(uri),
      controller,
      files,
      activeRuns,
      () => ({
        submit: async () => ({
          run: { id: `run-overlap-${order}`, cell: "cell-1", revision: 3, started: false, outcome: null, outputs: { count: 0 } },
          pause: { id: `p-overlap-${order}`, reason: "run_failed" },
        }),
        wait: () => {
          overlapWaitCalls += 1;
          return new Promise((resolve, reject) => {
            resolveOverlapWait = resolve;
            rejectOverlapWait = reject;
          });
        },
        stopRun: () => new Promise((_, reject) => {
          rejectOverlapStop = reject;
        }),
        preview: async () => ({ count: 0, outputs: [] }),
      }),
      () => {
        totalErrors += 1;
      },
    );
    const [trackedOverlap] = [...activeRuns.get(uri.toString())];
    const stopPromise = trackedOverlap.cancel();
    const refreshPromise = trackedOverlap.refresh().catch(() => {
      totalErrors += 1;
    });
    await new Promise((r) => setTimeout(r, 10));

    if (order === "refresh_expires_first") {
      rejectOverlapWait(new CliError("Run expired", "run_not_found"));
      await refreshPromise;
      assert.equal(totalErrors, 1);
      assert.equal(activeRuns.size, 0);
      rejectOverlapStop(new CliError("Run expired", "run_not_found"));
      await stopPromise;
      assert.equal(totalErrors, 1, "delayed Stop expiry after Refresh expiry must not emit 2nd error");
    } else if (order === "stop_expires_first") {
      rejectOverlapStop(new CliError("Run expired", "run_not_found"));
      await stopPromise;
      assert.equal(totalErrors, 1);
      assert.equal(activeRuns.size, 0);
      rejectOverlapWait(new CliError("Run expired", "run_not_found"));
      await refreshPromise;
      assert.equal(totalErrors, 1, "delayed Refresh expiry after Stop expiry must not emit 2nd error");
    } else {
      resolveOverlapWait({
        run: { id: `run-overlap-${order}`, cell: "cell-1", revision: 3, started: true, outcome: "succeeded", outputs: { count: 0 } },
        pause: null,
      });
      await refreshPromise;
      assert.equal(totalErrors, 0);
      assert.equal(activeRuns.size, 0);
      rejectOverlapStop(new CliError("Run expired", "run_not_found"));
      await stopPromise;
      assert.equal(totalErrors, 0, "delayed Stop rejection after confirmed completion must be suppressed");
    }
    assert.equal(overlapWaitCalls, 1);
    assert.equal(activeRuns.size, 0);
  }
  files.dispose();
}

async function testPausedAndUnresolvedRunsEndWithUndefinedSuccess() {
  const sessionId = "6".repeat(32);
  const uri = sessionUriForNotebook(MockUri.file("/tmp/paused-success.tb"), sessionId);
  const files = new SessionFiles(() => ({
    status: async () => ({
      id: sessionId,
      path: "/tmp/paused-success.tb",
      cells: [{ id: "cell-1", type: "code", revision: 3, source: "x = 1", outputs: { count: 0 } }],
    }),
  }));
  await files.readFile(uri);
  const activeRuns = new Map();
  const { controller, execs } = makeController();

  // 1. Paused run whose outcome is null ends with `undefined` (NOT `false`!), and later succeeds on refresh.
  await executeCell(
    makeCell(uri),
    controller,
    files,
    activeRuns,
    () => ({
      submit: async () => ({
        run: { id: "run-paused-ok", cell: "cell-1", revision: 3, started: false, outcome: null, outputs: { count: 0 } },
        pause: { id: "p-1", reason: "run_failed" },
      }),
      wait: async () => ({
        run: { id: "run-paused-ok", cell: "cell-1", revision: 3, started: true, outcome: "succeeded", outputs: { count: 0 } },
        pause: null,
      }),
      stopRun: async () => ({ kind: "interrupt_acknowledged" }),
      preview: async () => ({ count: 0, outputs: [] }),
    }),
  );
  assert.equal(execs[0].ended, true);
  assert.equal(
    execs[0].succeeded,
    undefined,
    "paused run with unresolved outcome must call execution.end(undefined), not false",
  );
  const [pausedTracked] = [...activeRuns.get(uri.toString())];
  const laterState = await pausedTracked.refresh();
  assert.equal(laterState?.run.outcome, "succeeded");
  assert.equal(activeRuns.size, 0);

  // 2. Detached / transient wait failure (unresolved outcome) also calls execution.end(undefined).
  await assert.rejects(
    executeCell(
      makeCell(uri),
      controller,
      files,
      activeRuns,
      () => ({
        submit: async () => ({
          run: { id: "run-detached", cell: "cell-1", revision: 3, started: true, outcome: null, outputs: { count: 0 } },
          pause: null,
        }),
        wait: async () => {
          throw new CliError("Connection dropped", "other");
        },
        stopRun: async () => ({ kind: "interrupt_acknowledged" }),
        preview: async () => ({ count: 0, outputs: [] }),
      }),
    ),
    /Connection dropped/,
  );
  assert.equal(execs[1].ended, true);
  assert.equal(execs[1].succeeded, undefined);
  activeRuns.clear();

  // 3. Explicit outcome "unknown" ends with undefined; "failed" ends with false; "succeeded" ends with true.
  for (const [outcome, expected] of [
    ["unknown", undefined],
    ["failed", false],
    ["succeeded", true],
  ]) {
    await executeCell(
      makeCell(uri),
      controller,
      files,
      activeRuns,
      () => ({
        submit: async () => ({
          run: { id: `run-${outcome}`, cell: "cell-1", revision: 3, started: true, outcome, outputs: { count: 0 } },
          pause: null,
        }),
        wait: async () => {
          throw new Error("should not wait on terminal submit");
        },
        stopRun: async () => ({ kind: "interrupt_acknowledged" }),
        preview: async () => ({ count: 0, outputs: [] }),
      }),
    );
    assert.equal(execs[execs.length - 1].succeeded, expected);
  }
  files.dispose();
}

async function testConfirmedCancellationPreservedOverDelayedPausedOrErroredObservation() {
  const sessionId = "7".repeat(32);
  const uri = sessionUriForNotebook(MockUri.file("/tmp/cancel-latch.tb"), sessionId);
  const files = new SessionFiles(() => ({
    status: async () => ({
      id: sessionId,
      path: "/tmp/cancel-latch.tb",
      cells: [{ id: "cell-1", type: "code", revision: 3, source: "x = 1", outputs: { count: 0 } }],
    }),
  }));
  await files.readFile(uri);
  const activeRuns = new Map();
  const { controller, execs } = makeController();

  // Case 1: Delayed observation resolves with non-terminal `paused` AFTER Stop confirmed `canceled`.
  let resolveWaitPaused;
  statusMessages.length = 0;
  const runPaused = executeCell(
    makeCell(uri),
    controller,
    files,
    activeRuns,
    () => ({
      submit: async () => ({
        run: { id: "run-cancel-paused", cell: "cell-1", revision: 3, started: false, outcome: null, outputs: { count: 0 } },
        pause: null,
      }),
      wait: () => new Promise((resolve) => {
        resolveWaitPaused = resolve;
      }),
      stopRun: async () => ({
        kind: "canceled",
        state: {
          run: { id: "run-cancel-paused", cell: "cell-1", revision: 3, started: false, outcome: "canceled", outputs: { count: 0 } },
          pause: null,
        },
      }),
      preview: async () => ({ count: 0, outputs: [] }),
    }),
  );

  await new Promise((r) => setTimeout(r, 15));
  execs[0].triggerCancel();
  // Let Stop finish and latch confirmed cancellation BEFORE the delayed wait resolves.
  await new Promise((r) => setTimeout(r, 15));
  assert.equal(activeRuns.size, 0, "confirmed cancellation must untrack immediately");

  // Delayed observation now resolves with non-terminal `paused` status: MUST NOT overwrite `false`!
  resolveWaitPaused({
    run: { id: "run-cancel-paused", cell: "cell-1", revision: 3, started: false, outcome: null, outputs: { count: 0 } },
    pause: { id: "pause-late", reason: "run_failed" },
  });
  await runPaused;
  assert.equal(execs[0].ended, true);
  assert.equal(
    execs[0].succeeded,
    false,
    "delayed paused observation after Stop confirmed cancellation must preserve succeeded=false",
  );
  assert.ok(
    statusMessages.some((m) => m.includes("Run canceled.")),
    `expected canceled status message, got ${JSON.stringify(statusMessages)}`,
  );
  assert.ok(
    !statusMessages.some((m) => m.includes("Queue paused")),
    `delayed paused observation must not overwrite canceled status, got ${JSON.stringify(statusMessages)}`,
  );
  assert.equal(activeRuns.size, 0);

  // Case 2: Delayed observation throws a connection error AFTER Stop confirmed `canceled`.
  let rejectWaitError;
  statusMessages.length = 0;
  const runErrored = executeCell(
    makeCell(uri),
    controller,
    files,
    activeRuns,
    () => ({
      submit: async () => ({
        run: { id: "run-cancel-err", cell: "cell-1", revision: 3, started: false, outcome: null, outputs: { count: 0 } },
        pause: null,
      }),
      wait: () => new Promise((_, reject) => {
        rejectWaitError = reject;
      }),
      stopRun: async () => ({
        kind: "canceled",
        state: {
          run: { id: "run-cancel-err", cell: "cell-1", revision: 3, started: false, outcome: "canceled", outputs: { count: 0 } },
          pause: null,
        },
      }),
      preview: async () => ({ count: 0, outputs: [] }),
    }),
  );

  await new Promise((r) => setTimeout(r, 15));
  execs[1].triggerCancel();
  await new Promise((r) => setTimeout(r, 15));
  assert.equal(activeRuns.size, 0);

  // Delayed observation now rejects with a connection error: MUST preserve confirmed cancellation!
  rejectWaitError(new CliError("Connection reset by peer", "other"));
  await runErrored;
  assert.equal(execs[1].ended, true);
  assert.equal(
    execs[1].succeeded,
    false,
    "delayed connection error after Stop confirmed cancellation must preserve succeeded=false",
  );
  assert.ok(
    statusMessages.some((m) => m.includes("Run canceled.")),
    `expected canceled status message, got ${JSON.stringify(statusMessages)}`,
  );
  assert.equal(activeRuns.size, 0);

  files.dispose();
}

await testStopFailureKeepsObservingAndAllowsRetry();
await testPausedQueueCancelDuringSubmitAndTrackingUntilCancelled();
await testRevisionMismatchRefusesOutputs();
await testCliCancelInterruptSchemasAndMetadataWait();
await testLegacyIpynbTbAndTbTbUriReopening();
await testBothStopAndWaitFailureRetainTrackingForRecoveryAndRetry();
await testPausedRunInterruptAckDoesNotDropTrackingAndResumeObserves();
await testCloseReopenAndStartRunBNeverLosesTrackingWhenRunACompletes();
await testOverlappingRefreshOrderingHeadless();
await testExpiredRunNotFoundUntrackedAcrossRefreshWhileTransientRetained();
await testPausedAndUnresolvedRunsEndWithUndefinedSuccess();
await testConfirmedCancellationPreservedOverDelayedPausedOrErroredObservation();
process.stdout.write("VS Code unit tests passed (all 12 suites).\n");
