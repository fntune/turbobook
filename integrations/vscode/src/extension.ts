import { createHash } from "node:crypto";
import { isAbsolute } from "node:path";
import { inspect } from "node:util";
import * as vscode from "vscode";
import { z } from "zod";
import { cellIdentity, cellKind, Cli, CliError, notebookMetadata } from "./cli";
import type { NotebookMetadata, Output, OutputPreview, RunStateResult, StopRunResult } from "./cli";

export { Cli, CliError };
export type { StopRunResult };

const scheme = "turbobook";
const notebookType = "turbobook-session";
const suffix = ".turbobook-session";
const uriVersion = "v2";
const cellMetadata = cellIdentity.extend({ type: cellKind, sourceDigest: z.string() });

export function isSupportedNotebookPath(path: string): boolean {
  return /\.(tb|ipynb)$/i.test(path);
}

export function sessionUriForNotebook(file: vscode.Uri, sessionId: string): vscode.Uri {
  return file.with({
    scheme,
    path: file.path + suffix,
    query: sessionFingerprint(sessionId),
    fragment: uriVersion,
  });
}

export function notebookPathCandidatesFromSessionUri(uri: vscode.Uri): string[] {
  const base = uri.path.slice(0, -suffix.length);
  const toFsPath = (path: string) =>
    uri.with({ scheme: "file", path, query: "", fragment: "" }).fsPath;
  if (uri.fragment === uriVersion) {
    return [toFsPath(base)];
  }
  if (isSupportedNotebookPath(base)) {
    // Legacy unversioned URIs stripped `.tb` before appending `.turbobook-session`,
    // so `/dir/book.ipynb.tb` encoded as `/dir/book.ipynb.turbobook-session` and
    // `/dir/book.tb.tb` encoded as `/dir/book.tb.turbobook-session`.
    return [toFsPath(base), toFsPath(`${base}.tb`)];
  }
  return [toFsPath(`${base}.tb`)];
}

export function notebookPathFromSessionUri(uri: vscode.Uri): string {
  return notebookPathCandidatesFromSessionUri(uri)[0]!;
}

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
    const uri = sessionUriForNotebook(file, data.id);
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
    const candidates = notebookPathCandidatesFromSessionUri(uri);
    const request = ++this.nextRequest;
    let lastError: unknown;
    for (const notebook of candidates) {
      try {
        const data = await this.client().status({ notebook }, { previews: true });
        if (sessionFingerprint(data.id) !== uri.query) {
          lastError = new CliError(
            "The Python session ended. Open the Live Notebook again.",
            "session_unavailable",
          );
          continue;
        }
        return (this.setSnapshot(uri, data, request) ?? this.liveFile(uri)).content;
      } catch (error) {
        lastError = error;
      }
    }
    throw lastError;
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
    if (
      uri.scheme !== scheme
      || !uri.path.endsWith(suffix)
      || !/^[a-f0-9]{64}$/.test(uri.query)
      || (uri.fragment !== "" && uri.fragment !== uriVersion)
    ) {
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

export function deserializeNotebookMetadata(data: NotebookMetadata): vscode.NotebookData {
  return new vscode.NotebookData(data.cells.map((cell) => {
    const kind = cell.type === "markdown"
      ? vscode.NotebookCellKind.Markup
      : vscode.NotebookCellKind.Code;
    const language = cell.type === "markdown"
      ? "markdown"
      : cell.type === "sql"
        ? "sql"
        : "python";
    const item = new vscode.NotebookCellData(kind, cell.source, language);
    item.metadata = {
      id: cell.id,
      revision: cell.revision,
      type: cell.type,
      sourceDigest: sourceDigest(cell.source),
    };
    item.outputs = renderPreview(cell.preview ?? [], cell.outputs.count);
    return item;
  }));
}

const serializer: vscode.NotebookSerializer = {
  deserializeNotebook(content) {
    const data = notebookMetadata.parse(JSON.parse(new TextDecoder().decode(content)));
    return deserializeNotebookMetadata(data);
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

export interface ActiveRun {
  readonly runId?: string;
  cancel(): Promise<void>;
  refresh(): Promise<RunStateResult | undefined>;
  detach(): void;
}

type ExecutionCli = Pick<Cli, "submit" | "wait" | "preview"> & {
  stopRun(session: string, runId: string, started?: boolean): Promise<StopRunResult | RunStateResult | void>;
};

function normalizeStopResult(result: StopRunResult | RunStateResult | void): StopRunResult {
  if (!result) {
    return { kind: "interrupt_acknowledged" };
  }
  if ("kind" in result) {
    return result;
  }
  if (result.run.outcome === "canceled") {
    return { kind: "canceled", state: result };
  }
  return { kind: "interrupt_acknowledged" };
}

export async function executeCell(
  cell: vscode.NotebookCell,
  controller: vscode.NotebookController,
  files: SessionFiles,
  activeRuns: Map<string, Set<ActiveRun>>,
  client: () => ExecutionCli = configuredCli,
  onStopError?: (error: unknown) => void,
): Promise<void> {
  const identity = cellMetadata.safeParse(cell.metadata);
  if (!identity.success) {
    throw new CliError("New cells cannot run from VS Code yet. Add the cell in Turbobook.", "other");
  }
  if (cell.kind !== vscode.NotebookCellKind.Code || identity.data.type === "markdown") {
    throw new CliError("Markdown cells cannot be executed.", "other");
  }
  if (identity.data.sourceDigest !== sourceDigest(cell.document.getText())) {
    throw new CliError("This cell differs from the live notebook. Refresh before running it.", "source_changed");
  }
  const session = files.session(cell.notebook.uri);
  const execution = controller.createNotebookCellExecution(cell);
  execution.start(Date.now());
  let succeeded: boolean | undefined;
  let cancelRequested = execution.token.isCancellationRequested;
  let activeRun: { id: string; started: boolean } | undefined;
  let confirmedOutcome: RunStateResult | undefined;
  let runExpired = false;
  let runTerminated = false;
  let terminalRevisionError: CliError | undefined;
  let revisionErrorReported = false;
  let latestState: RunStateResult | undefined;
  let executionEnded = false;
  interface ObserveAttempt {
    promise: Promise<RunStateResult>;
    refreshAttached: boolean;
    executeAttached: boolean;
    errorReported: boolean;
  }

  let stopInFlight: Promise<StopRunResult | undefined> | undefined;
  let observeInFlight: ObserveAttempt | undefined;
  const cli = client();

  const latchedOutcome = (): RunStateResult | undefined => confirmedOutcome;

  const outcomeSucceeded = (outcome: RunStateResult["run"]["outcome"]): boolean | undefined =>
    outcome === "succeeded"
      ? true
      : outcome === "failed" || outcome === "interrupted" || outcome === "canceled"
        ? false
        : undefined;

  const notebookKey = cell.notebook.uri.toString();
  let notebookRuns = activeRuns.get(notebookKey);
  if (!notebookRuns) {
    notebookRuns = new Set();
    activeRuns.set(notebookKey, notebookRuns);
  }

  const untrack = () => {
    notebookRuns.delete(entry);
    // Identity-check the Set before deleting the map key so closing + reopening a
    // notebook and starting a new run B never loses B's tracking when A completes.
    if (notebookRuns.size === 0 && activeRuns.get(notebookKey) === notebookRuns) {
      activeRuns.delete(notebookKey);
    }
  };

  const hasTerminalRunOutcome = (cause: unknown, expectedRunId?: string, expectedCellId?: string): boolean => {
    if (!cause || typeof cause !== "object") {
      return false;
    }
    const candidate = cause as { id?: unknown; cell?: unknown; outcome?: unknown };
    if (expectedRunId !== undefined && candidate.id !== expectedRunId) {
      return false;
    }
    if (expectedCellId !== undefined && candidate.cell !== expectedCellId) {
      return false;
    }
    return candidate.outcome !== null && candidate.outcome !== undefined;
  };

  const isTerminalRevisionError = (error: unknown): boolean =>
    error instanceof CliError
    && error.kind === "source_changed"
    && hasTerminalRunOutcome(error.cause, activeRun?.id, identity.data.id);

  const claimTerminalRevisionError = (): boolean => {
    if (revisionErrorReported) {
      return false;
    }
    revisionErrorReported = true;
    return true;
  };

  const validateRunIdentity = (run: RunStateResult["run"]) => {
    if (run.cell !== identity.data.id) {
      throw new CliError("Could not confirm the result for this cell.", "other", run);
    }
    if (run.revision !== identity.data.revision) {
      throw new CliError(
        "This cell changed in Turbobook. Refresh before running it.",
        "source_changed",
        run,
      );
    }
  };

  const recordState = (state: RunStateResult): RunStateResult => {
    if (confirmedOutcome) {
      return confirmedOutcome;
    }
    if (terminalRevisionError) {
      throw terminalRevisionError;
    }
    if (activeRun && state.run.id !== activeRun.id) {
      throw new CliError("Could not confirm the result for this cell.", "other", state.run);
    }
    if (state.run.cell !== identity.data.id) {
      throw new CliError("Could not confirm the result for this cell.", "other", state.run);
    }
    // Separate completion tracking from output validation: if the SAME runId for this
    // cell reached a confirmed terminal outcome at a different revision, untrack it
    // before rejecting with `source_changed` so subsequent refreshes do not loop forever.
    if (state.run.revision !== identity.data.revision) {
      const error = new CliError(
        "This cell changed in Turbobook. Refresh before running it.",
        "source_changed",
        state.run,
      );
      if (state.run.outcome !== null) {
        runTerminated = true;
        terminalRevisionError ??= error;
        untrack();
      }
      throw error;
    }
    latestState = state;
    if (state.run.outcome !== null) {
      confirmedOutcome = state;
      runTerminated = true;
      succeeded = outcomeSucceeded(state.run.outcome);
      untrack();
    }
    return confirmedOutcome ?? state;
  };

  const startObserve = (caller: "execute" | "refresh" | "stop"): ObserveAttempt => {
    if (!observeInFlight) {
      const target = activeRun!;
      const attempt: ObserveAttempt = {
        promise: undefined as unknown as Promise<RunStateResult>,
        refreshAttached: caller === "refresh",
        executeAttached: caller === "execute",
        errorReported: false,
      };
      const promise = Promise.resolve(cli.wait(session, target.id))
        .then((state) => {
          if (confirmedOutcome) {
            return confirmedOutcome;
          }
          if (terminalRevisionError) {
            throw terminalRevisionError;
          }
          if (state.run.id === target.id) {
            activeRun = { id: state.run.id, started: state.run.started ?? target.started };
          }
          return recordState(state);
        })
        .catch((error) => {
          if (confirmedOutcome) {
            return confirmedOutcome;
          }
          if (terminalRevisionError && error instanceof CliError && error.kind === "source_changed") {
            throw terminalRevisionError;
          }
          if (error instanceof CliError && error.kind === "run_not_found") {
            const alreadyExpired = runExpired;
            runExpired = true;
            untrack();
            if (alreadyExpired && latestState) {
              return latestState;
            }
          } else if (
            error instanceof CliError
            && error.kind === "source_changed"
            && hasTerminalRunOutcome(error.cause, target.id, identity.data.id)
          ) {
            runTerminated = true;
            terminalRevisionError ??= error;
            untrack();
          }
          throw error;
        })
        .finally(() => {
          if (observeInFlight === attempt) {
            observeInFlight = undefined;
          }
        });
      attempt.promise = promise;
      observeInFlight = attempt;
    } else if (caller === "refresh") {
      observeInFlight.refreshAttached = true;
    } else if (caller === "execute") {
      observeInFlight.executeAttached = true;
    }
    return observeInFlight;
  };

  const claimAttemptError = (
    attempt: ObserveAttempt,
    caller: "execute" | "refresh" | "stop",
    error: unknown,
  ): boolean => {
    if (attempt.errorReported) {
      return false;
    }
    if (caller === "refresh" && attempt.executeAttached) {
      return false;
    }
    if (caller === "stop" && (attempt.executeAttached || attempt.refreshAttached)) {
      return false;
    }
    if (isTerminalRevisionError(error) && !claimTerminalRevisionError()) {
      attempt.errorReported = true;
      return false;
    }
    attempt.errorReported = true;
    return true;
  };

  const observeForExecute = async (waitForStopOnError: boolean): Promise<RunStateResult | undefined> => {
    if (confirmedOutcome) {
      return confirmedOutcome;
    }
    if (terminalRevisionError) {
      return undefined;
    }
    if (!activeRun) {
      throw new CliError("No active run to observe.", "other");
    }
    const observation = startObserve("execute");
    try {
      return await observation.promise;
    } catch (observeError) {
      if (waitForStopOnError && stopInFlight) {
        await stopInFlight;
      }
      const confirmed = latchedOutcome();
      if (confirmed) {
        return confirmed;
      }
      if (!claimAttemptError(observation, "execute", observeError)) {
        return undefined;
      }
      throw observeError;
    }
  };

  const runStopAttempt = (): Promise<StopRunResult | undefined> => {
    cancelRequested = true;
    if (!activeRun || confirmedOutcome || runExpired || runTerminated) {
      return Promise.resolve(undefined);
    }
    if (!stopInFlight) {
      const target = activeRun;
      const attempt = (async (): Promise<StopRunResult | undefined> => {
        let rawResult: StopRunResult | RunStateResult | void;
        try {
          rawResult = await cli.stopRun(session, target.id, target.started);
        } catch (error) {
          const alreadySettled = Boolean(latchedOutcome() || runExpired || runTerminated);
          if (error instanceof CliError && error.kind === "run_not_found") {
            runExpired = true;
            untrack();
          }
          // Keep observing and keep the run tracked on transient stop failure so the
          // user can retry Stop without fabricating interruption. Suppress delayed
          // Stop rejections once completion, termination, or expiry was already handled.
          if (!alreadySettled) {
            onStopError?.(error);
          }
          return undefined;
        }
        const result = normalizeStopResult(rawResult);
        if (latchedOutcome() || runExpired || runTerminated) {
          return result;
        }
        if (result.kind === "canceled") {
          try {
            const confirmed = recordState(result.state);
            if (executionEnded) {
              const label = confirmed.run.outcome
                ? outcomeLabel[confirmed.run.outcome]
                : outcomeLabel.canceled;
              vscode.window.setStatusBarMessage(`Turbobook: ${label}`, 6500);
            }
          } catch (recordError) {
            if (isTerminalRevisionError(recordError)) {
              if (onStopError && claimTerminalRevisionError()) {
                onStopError(recordError);
              }
            } else {
              onStopError?.(recordError);
            }
            return undefined;
          }
        } else if (executionEnded && !latchedOutcome() && !runExpired && !runTerminated) {
          // Non-terminal interrupt_acknowledged or already_settled: NEVER drop
          // tracking until cli.wait confirms the actual terminal outcome.
          const observation = startObserve("stop");
          try {
            const state = await observation.promise;
            if (!runExpired && !runTerminated && !observation.refreshAttached && !observation.executeAttached) {
              const status = state.pause
                ? pauseLabel(state.pause.reason)
                : state.run.outcome
                  ? outcomeLabel[state.run.outcome]
                  : "Run queued.";
              vscode.window.setStatusBarMessage(`Turbobook: ${status}`, 6500);
            }
          } catch (waitError) {
            // Single-caller error reporting: if executeCell or Refresh is already
            // awaiting this shared observation, that caller owns reporting the error.
            if (onStopError && claimAttemptError(observation, "stop", waitError)) {
              onStopError(waitError);
            }
          }
        }
        return result;
      })().finally(() => {
        if (stopInFlight === attempt) {
          stopInFlight = undefined;
        }
      });
      stopInFlight = attempt;
    }
    return stopInFlight;
  };

  const requestStop = (): Promise<void> => runStopAttempt().then(() => undefined);

  const refreshObservation = async (): Promise<RunStateResult | undefined> => {
    if (confirmedOutcome) {
      return confirmedOutcome;
    }
    if (terminalRevisionError) {
      if (claimTerminalRevisionError()) {
        throw terminalRevisionError;
      }
      return undefined;
    }
    if (!activeRun || runExpired || runTerminated) {
      return latestState;
    }
    const observation = startObserve("refresh");
    let state: RunStateResult;
    try {
      state = await observation.promise;
    } catch (waitError) {
      if (claimAttemptError(observation, "refresh", waitError)) {
        throw waitError;
      }
      return undefined;
    }
    if (!runExpired && !runTerminated) {
      const status = state.pause
        ? pauseLabel(state.pause.reason)
        : state.run.outcome
          ? outcomeLabel[state.run.outcome]
          : "Run queued.";
      vscode.window.setStatusBarMessage(`Turbobook: ${status}`, 6500);
    }
    return state;
  };

  const entry: ActiveRun = {
    get runId() {
      return activeRun?.id;
    },
    cancel: requestStop,
    refresh: refreshObservation,
    detach: untrack,
  };
  notebookRuns.add(entry);
  const cancelSubscription = execution.token.onCancellationRequested(() => {
    void requestStop();
  });

  try {
    if (cancelRequested) {
      vscode.window.setStatusBarMessage(`Turbobook: ${outcomeLabel.canceled}`, 6500);
      return;
    }
    const submitted = await cli.submit(session, identity.data);
    validateRunIdentity(submitted.run);
    activeRun = { id: submitted.run.id, started: submitted.run.started ?? false };
    let finalState: RunStateResult | undefined = recordState(submitted);
    if (!latchedOutcome()) {
      // Process pending cancellation immediately after receiving ANY non-terminal
      // run ID, including runs submitted onto a paused queue.
      if (cancelRequested) {
        void runStopAttempt();
      }
      if (!submitted.pause) {
        finalState = await observeForExecute(true);
      }
    }
    if (!latchedOutcome() && !runExpired && !runTerminated && cancelRequested) {
      const stopResult = await runStopAttempt();
      const confirmed = latchedOutcome();
      if (confirmed) {
        finalState = confirmed;
      } else if (
        !runExpired
        && !runTerminated
        && stopResult
        && (stopResult.kind === "interrupt_acknowledged" || stopResult.kind === "already_settled")
      ) {
        // Queue resumed or run transitioned out of waiting before Stop arrived:
        // resume observation via cli.wait and keep tracking until terminal outcome.
        finalState = await observeForExecute(false);
      }
    } else if (stopInFlight) {
      const stopResult = await stopInFlight;
      const confirmed = latchedOutcome();
      if (confirmed) {
        finalState = confirmed;
      } else if (
        !runExpired
        && !runTerminated
        && stopResult
        && (stopResult.kind === "interrupt_acknowledged" || stopResult.kind === "already_settled")
      ) {
        finalState = await observeForExecute(false);
      }
    }
    if (terminalRevisionError) {
      if (claimTerminalRevisionError()) {
        throw terminalRevisionError;
      }
      return;
    }
    if (!finalState) {
      return;
    }
    finalState = latchedOutcome() ?? recordState(finalState);
    const { run, pause } = finalState;
    succeeded = outcomeSucceeded(run.outcome);
    if (!runExpired) {
      const status = pause ? pauseLabel(pause.reason) : run.outcome ? outcomeLabel[run.outcome] : "Run queued.";
      vscode.window.setStatusBarMessage(`Turbobook: ${status}`, 6500);
    }
    if (run.outcome !== null) {
      const preview = run.outputs.count > 0 ? await cli.preview(session, run.id) : { count: 0, outputs: [] };
      const outputs = renderPreview(preview.outputs, preview.count);
      await execution.replaceOutput(outputs);
    }
  } finally {
    executionEnded = true;
    cancelSubscription.dispose();
    // Retain run tracking from server acceptance until a confirmed terminal result,
    // explicit server `run_not_found` expiry, or explicit user detach — even when
    // BOTH Stop and observation wait fail transiently.
    if (!activeRun || latchedOutcome() || runExpired || runTerminated) {
      untrack();
    }
    execution.end(succeeded, Date.now());
  }
}

export function activate(context: vscode.ExtensionContext): void {
  const files = new SessionFiles();
  const activeRuns = new Map<string, Set<ActiveRun>>();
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
      const tracked = [...(activeRuns.get(uri.toString()) ?? [])];
      if (tracked.length > 0) {
        const settled = await Promise.allSettled(tracked.map((run) => run.refresh()));
        let anyTerminal = false;
        for (const item of settled) {
          if (item.status === "fulfilled" && item.value?.run.outcome) {
            anyTerminal = true;
          } else if (item.status === "rejected") {
            if (
              item.reason instanceof CliError
              && item.reason.kind === "source_changed"
              && item.reason.cause
              && typeof item.reason.cause === "object"
              && "outcome" in item.reason.cause
              && (item.reason.cause as { outcome?: unknown }).outcome !== null
              && (item.reason.cause as { outcome?: unknown }).outcome !== undefined
            ) {
              anyTerminal = true;
            }
            void vscode.window.showErrorMessage(reportError(item.reason));
          }
        }
        if (anyTerminal) {
          await files.refresh(uri);
        }
      }
    } catch (error) {
      void vscode.window.showErrorMessage(reportError(error));
    }
  };
  controller.supportedLanguages = ["python", "sql"];
  controller.interruptHandler = async (notebook) => {
    const running = [...(activeRuns.get(notebook.uri.toString()) ?? [])];
    await Promise.allSettled(running.map((item) => item.cancel()));
  };
  controller.executeHandler = async (cells, notebook) => {
    const [cell] = cells;
    if (notebook.uri.scheme !== scheme || !cell || cells.length !== 1) {
      void vscode.window.showErrorMessage("Run one existing cell in a Turbobook Live Notebook.");
      return;
    }
    try {
      await executeCell(cell, controller, files, activeRuns, configuredCli, (error) => {
        void vscode.window.showErrorMessage(reportError(error));
      });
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
        activeRuns.delete(document.uri.toString());
        files.close(document.uri);
      }
    }),
    vscode.commands.registerCommand("turbobook.openSession", async (argument: unknown) => {
      try {
        const notebook = argument ?? (await vscode.window.showOpenDialog({
          title: "Open a Turbobook Live Notebook",
          filters: { "Turbobook notebook": ["tb", "ipynb"] },
          canSelectMany: false,
        }))?.[0]?.fsPath;
        if (notebook === undefined) {
          return;
        }
        if (typeof notebook !== "string" || !isAbsolute(notebook) || !isSupportedNotebookPath(notebook)) {
          throw new CliError("Select an absolute .tb or .ipynb notebook path.", "other");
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
