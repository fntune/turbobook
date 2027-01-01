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

type ExecutionCli = Pick<Cli, "submit" | "wait" | "stopRun" | "preview">;
type CellIdentityMetadata = z.infer<typeof cellMetadata>;
type ObserveCaller = "execute" | "refresh" | "stop";

interface SharedObservation {
  promise: Promise<RunStateResult>;
  readonly callers: Set<ObserveCaller>;
  errorReported: boolean;
}

/**
 * Run lifecycle state machine:
 * - `submitting` -> `active` once the server accepts `cell run --detach`.
 * - Terminal phases (`confirmed`, `revision_mismatch_terminal`, `expired`) always
 *   untrack immediately via `transitionToTerminal` so tracking cannot leak or
 *   trigger duplicate observations after settlement.
 */
type RunPhase =
  | { kind: "submitting"; cancelRequested: boolean }
  | {
      kind: "active";
      readonly runId: string;
      started: boolean;
      cancelRequested: boolean;
      latest?: RunStateResult;
      observe?: SharedObservation;
    }
  | { readonly kind: "confirmed"; readonly runId: string; readonly state: RunStateResult }
  | {
      readonly kind: "revision_mismatch_terminal";
      readonly runId: string;
      readonly error: CliError;
      reported: boolean;
    }
  | { readonly kind: "expired"; readonly runId: string; readonly latest?: RunStateResult };

function outcomeSucceeded(outcome: RunStateResult["run"]["outcome"]): boolean | undefined {
  return outcome === "succeeded"
    ? true
    : outcome === "failed" || outcome === "interrupted" || outcome === "canceled"
      ? false
      : undefined;
}

function reportStatus(state: RunStateResult): void {
  const status = state.pause
    ? pauseLabel(state.pause.reason)
    : state.run.outcome
      ? outcomeLabel[state.run.outcome]
      : "Run queued.";
  vscode.window.setStatusBarMessage(`Turbobook: ${status}`, 6500);
}

function isTerminalRevisionCause(
  cause: unknown,
  expectedRunId?: string,
  expectedCellId?: string,
): boolean {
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
}

class RunTracker implements ActiveRun {
  private phase: RunPhase;
  private executionEnded = false;
  private stopInFlight?: Promise<StopRunResult | undefined>;
  private readonly notebookRuns: Set<ActiveRun>;

  constructor(
    private readonly cli: ExecutionCli,
    private readonly session: string,
    private readonly identity: CellIdentityMetadata,
    private readonly notebookKey: string,
    private readonly activeRuns: Map<string, Set<ActiveRun>>,
    initialCancelRequested: boolean,
    private readonly onStopError?: (error: unknown) => void,
  ) {
    this.phase = { kind: "submitting", cancelRequested: initialCancelRequested };
    let runs = activeRuns.get(notebookKey);
    if (!runs) {
      runs = new Set();
      activeRuns.set(notebookKey, runs);
    }
    this.notebookRuns = runs;
    this.notebookRuns.add(this);
  }

  get runId(): string | undefined {
    return this.phase.kind === "submitting" ? undefined : this.phase.runId;
  }

  detach(): void {
    this.notebookRuns.delete(this);
    // Identity-check the Set before deleting the map key so closing + reopening a
    // notebook and starting a new run B never loses B's tracking when A completes.
    if (this.notebookRuns.size === 0 && this.activeRuns.get(this.notebookKey) === this.notebookRuns) {
      this.activeRuns.delete(this.notebookKey);
    }
  }

  isActive(): boolean {
    return this.phase.kind === "active";
  }

  isExpired(): boolean {
    return this.phase.kind === "expired";
  }

  isCancelRequested(): boolean {
    return (this.phase.kind === "submitting" || this.phase.kind === "active") && this.phase.cancelRequested;
  }

  confirmedSucceeded(): boolean | undefined {
    return this.phase.kind === "confirmed" ? outcomeSucceeded(this.phase.state.run.outcome) : undefined;
  }

  acceptSubmission(submitted: RunStateResult): RunStateResult {
    if (submitted.run.cell !== this.identity.id) {
      throw new CliError("Could not confirm the result for this cell.", "other", submitted.run);
    }
    if (submitted.run.revision !== this.identity.revision) {
      throw new CliError(
        "This cell changed in Turbobook. Refresh before running it.",
        "source_changed",
        submitted.run,
      );
    }
    const cancelRequested = this.phase.kind === "submitting" ? this.phase.cancelRequested : false;
    this.phase = {
      kind: "active",
      runId: submitted.run.id,
      started: submitted.run.started ?? false,
      cancelRequested,
    };
    return this.recordState(submitted);
  }

  finalizeState(state: RunStateResult): RunStateResult {
    return this.phase.kind === "confirmed" ? this.phase.state : this.recordState(state);
  }

  throwIfUnreportedRevisionError(): void {
    if (this.phase.kind === "revision_mismatch_terminal" && this.claimTerminalRevisionError()) {
      throw this.phase.error;
    }
  }

  markExecutionEnded(): void {
    this.executionEnded = true;
    // Retain run tracking from server acceptance until a confirmed terminal result,
    // explicit server `run_not_found` expiry, or explicit user detach.
    if (this.phase.kind !== "active") {
      this.detach();
    }
  }

  private confirmedState(): RunStateResult | undefined {
    return this.phase.kind === "confirmed" ? this.phase.state : undefined;
  }

  async observeForExecute(waitForStopOnError: boolean): Promise<RunStateResult | undefined> {
    if (this.phase.kind === "confirmed") {
      return this.phase.state;
    }
    if (this.phase.kind === "revision_mismatch_terminal") {
      return undefined;
    }
    if (this.phase.kind !== "active") {
      throw new CliError("No active run to observe.", "other");
    }
    const observation = this.startObserve("execute");
    try {
      return await observation.promise;
    } catch (observeError) {
      if (waitForStopOnError && this.stopInFlight) {
        await this.stopInFlight;
      }
      const confirmed = this.confirmedState();
      if (confirmed) {
        return confirmed;
      }
      if (!this.claimAttemptError(observation, "execute", observeError)) {
        return undefined;
      }
      throw observeError;
    }
  }

  async followUpStop(currentState: RunStateResult | undefined): Promise<RunStateResult | undefined> {
    const pendingStop = this.phase.kind === "active" && this.phase.cancelRequested
      ? this.runStopAttempt()
      : this.stopInFlight;
    if (!pendingStop) {
      return currentState;
    }
    const stopResult = await pendingStop;
    const confirmed = this.confirmedState();
    if (confirmed) {
      return confirmed;
    }
    if (
      this.isActive()
      && stopResult
      && (stopResult.kind === "interrupt_acknowledged" || stopResult.kind === "already_settled")
    ) {
      return await this.observeForExecute(false);
    }
    return currentState;
  }

  cancel(): Promise<void> {
    return this.runStopAttempt().then(() => undefined);
  }

  async refresh(): Promise<RunStateResult | undefined> {
    if (this.phase.kind === "confirmed") {
      return this.phase.state;
    }
    if (this.phase.kind === "revision_mismatch_terminal") {
      if (this.claimTerminalRevisionError()) {
        throw this.phase.error;
      }
      return undefined;
    }
    if (this.phase.kind === "expired") {
      return this.phase.latest;
    }
    if (this.phase.kind !== "active") {
      return undefined;
    }
    const observation = this.startObserve("refresh");
    let state: RunStateResult;
    try {
      state = await observation.promise;
    } catch (waitError) {
      if (this.claimAttemptError(observation, "refresh", waitError)) {
        throw waitError;
      }
      return undefined;
    }
    if (this.isActive()) {
      reportStatus(state);
    }
    return state;
  }

  private transitionToTerminal(next: Extract<RunPhase, { kind: "confirmed" | "revision_mismatch_terminal" | "expired" }>): void {
    this.phase = next;
    this.detach();
  }

  private isTerminalRevisionError(error: unknown): boolean {
    return error instanceof CliError
      && error.kind === "source_changed"
      && isTerminalRevisionCause(error.cause, this.runId, this.identity.id);
  }

  private claimTerminalRevisionError(): boolean {
    if (this.phase.kind !== "revision_mismatch_terminal" || this.phase.reported) {
      return false;
    }
    this.phase.reported = true;
    return true;
  }

  private recordState(state: RunStateResult): RunStateResult {
    if (this.phase.kind === "confirmed") {
      return this.phase.state;
    }
    if (this.phase.kind === "revision_mismatch_terminal") {
      throw this.phase.error;
    }
    if (this.phase.kind === "active" && state.run.id !== this.phase.runId) {
      throw new CliError("Could not confirm the result for this cell.", "other", state.run);
    }
    if (state.run.cell !== this.identity.id) {
      throw new CliError("Could not confirm the result for this cell.", "other", state.run);
    }
    // Separate completion tracking from output validation: if this run reached a
    // confirmed terminal outcome at a different revision, untrack before rejecting
    // with `source_changed` so subsequent refreshes do not loop forever.
    if (state.run.revision !== this.identity.revision) {
      const error = new CliError(
        "This cell changed in Turbobook. Refresh before running it.",
        "source_changed",
        state.run,
      );
      if (state.run.outcome !== null) {
        this.transitionToTerminal({
          kind: "revision_mismatch_terminal",
          runId: state.run.id,
          error,
          reported: false,
        });
      }
      throw error;
    }
    if (state.run.outcome !== null) {
      this.transitionToTerminal({ kind: "confirmed", runId: state.run.id, state });
      return state;
    }
    if (this.phase.kind === "active") {
      this.phase.latest = state;
    }
    return state;
  }

  private startObserve(caller: ObserveCaller): SharedObservation {
    if (this.phase.kind !== "active") {
      throw new CliError("No active run to observe.", "other");
    }
    const active = this.phase;
    if (active.observe) {
      active.observe.callers.add(caller);
      return active.observe;
    }
    const targetRunId = active.runId;
    const attempt: SharedObservation = {
      promise: undefined as unknown as Promise<RunStateResult>,
      callers: new Set([caller]),
      errorReported: false,
    };
    const promise = Promise.resolve(this.cli.wait(this.session, targetRunId))
      .then((state) => {
        if (this.phase.kind === "confirmed") {
          return this.phase.state;
        }
        if (this.phase.kind === "revision_mismatch_terminal") {
          throw this.phase.error;
        }
        if (this.phase.kind === "active" && state.run.id === targetRunId) {
          this.phase.started = state.run.started ?? this.phase.started;
        }
        return this.recordState(state);
      })
      .catch((error) => {
        if (this.phase.kind === "confirmed") {
          return this.phase.state;
        }
        if (
          this.phase.kind === "revision_mismatch_terminal"
          && error instanceof CliError
          && error.kind === "source_changed"
        ) {
          throw this.phase.error;
        }
        if (error instanceof CliError && error.kind === "run_not_found") {
          if (this.phase.kind === "expired") {
            if (this.phase.latest) {
              return this.phase.latest;
            }
          } else {
            const latest = this.phase.kind === "active" ? this.phase.latest : undefined;
            this.transitionToTerminal({ kind: "expired", runId: targetRunId, latest });
          }
        } else if (
          error instanceof CliError
          && error.kind === "source_changed"
          && isTerminalRevisionCause(error.cause, targetRunId, this.identity.id)
        ) {
          this.transitionToTerminal({
            kind: "revision_mismatch_terminal",
            runId: targetRunId,
            error,
            reported: false,
          });
        }
        throw error;
      })
      .finally(() => {
        if (this.phase.kind === "active" && this.phase.observe === attempt) {
          this.phase.observe = undefined;
        }
      });
    attempt.promise = promise;
    active.observe = attempt;
    return attempt;
  }

  private claimAttemptError(
    attempt: SharedObservation,
    caller: ObserveCaller,
    error: unknown,
  ): boolean {
    if (attempt.errorReported) {
      return false;
    }
    if (caller === "refresh" && attempt.callers.has("execute")) {
      return false;
    }
    if (caller === "stop" && (attempt.callers.has("execute") || attempt.callers.has("refresh"))) {
      return false;
    }
    if (this.isTerminalRevisionError(error) && !this.claimTerminalRevisionError()) {
      attempt.errorReported = true;
      return false;
    }
    attempt.errorReported = true;
    return true;
  }

  private runStopAttempt(): Promise<StopRunResult | undefined> {
    if (this.phase.kind === "submitting") {
      this.phase.cancelRequested = true;
      return Promise.resolve(undefined);
    }
    if (this.phase.kind !== "active") {
      return Promise.resolve(undefined);
    }
    this.phase.cancelRequested = true;
    if (!this.stopInFlight) {
      const targetRunId = this.phase.runId;
      const targetStarted = this.phase.started;
      const attempt = (async (): Promise<StopRunResult | undefined> => {
        let result: StopRunResult;
        try {
          result = await this.cli.stopRun(this.session, targetRunId, targetStarted);
        } catch (error) {
          const alreadySettled = this.phase.kind !== "active";
          if (error instanceof CliError && error.kind === "run_not_found" && this.phase.kind === "active") {
            this.transitionToTerminal({
              kind: "expired",
              runId: targetRunId,
              latest: this.phase.latest,
            });
          }
          // Retain tracking on transient stop failure so the user can retry Stop;
          // suppress delayed rejections once settlement was already handled.
          if (!alreadySettled) {
            this.onStopError?.(error);
          }
          return undefined;
        }
        if (this.phase.kind !== "active") {
          return result;
        }
        if (result.kind === "canceled") {
          try {
            const confirmed = this.recordState(result.state);
            if (this.executionEnded) {
              reportStatus(confirmed);
            }
          } catch (recordError) {
            if (this.isTerminalRevisionError(recordError)) {
              if (this.onStopError && this.claimTerminalRevisionError()) {
                this.onStopError(recordError);
              }
            } else {
              this.onStopError?.(recordError);
            }
            return undefined;
          }
        } else if (this.executionEnded) {
          // Non-terminal ack after executeCell exited: keep tracking until wait confirms outcome.
          const observation = this.startObserve("stop");
          try {
            const state = await observation.promise;
            if (
              this.isActive()
              && !observation.callers.has("refresh")
              && !observation.callers.has("execute")
            ) {
              reportStatus(state);
            }
          } catch (waitError) {
            if (this.onStopError && this.claimAttemptError(observation, "stop", waitError)) {
              this.onStopError(waitError);
            }
          }
        }
        return result;
      })().finally(() => {
        if (this.stopInFlight === attempt) {
          this.stopInFlight = undefined;
        }
      });
      this.stopInFlight = attempt;
    }
    return this.stopInFlight;
  }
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
  const cli = client();
  const tracker = new RunTracker(
    cli,
    session,
    identity.data,
    cell.notebook.uri.toString(),
    activeRuns,
    execution.token.isCancellationRequested,
    onStopError,
  );
  const cancelSubscription = execution.token.onCancellationRequested(() => {
    void tracker.cancel();
  });
  let succeeded: boolean | undefined;

  try {
    if (tracker.isCancelRequested()) {
      vscode.window.setStatusBarMessage(`Turbobook: ${outcomeLabel.canceled}`, 6500);
      return;
    }
    const submitted = await cli.submit(session, identity.data);
    let finalState: RunStateResult | undefined = tracker.acceptSubmission(submitted);
    if (tracker.isActive()) {
      // Process pending cancellation immediately after receiving ANY non-terminal
      // run ID, including runs submitted onto a paused queue.
      if (tracker.isCancelRequested()) {
        void tracker.cancel();
      }
      if (!submitted.pause) {
        finalState = await tracker.observeForExecute(true);
      }
    }
    finalState = await tracker.followUpStop(finalState);
    tracker.throwIfUnreportedRevisionError();
    if (!finalState) {
      return;
    }
    finalState = tracker.finalizeState(finalState);
    const { run } = finalState;
    succeeded = outcomeSucceeded(run.outcome);
    if (!tracker.isExpired()) {
      reportStatus(finalState);
    }
    if (run.outcome !== null) {
      const preview = run.outputs.count > 0 ? await cli.preview(session, run.id) : { count: 0, outputs: [] };
      const outputs = renderPreview(preview.outputs, preview.count);
      await execution.replaceOutput(outputs);
    }
  } finally {
    cancelSubscription.dispose();
    tracker.markExecutionEnded();
    execution.end(succeeded ?? tracker.confirmedSucceeded(), Date.now());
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
              && isTerminalRevisionCause(item.reason.cause)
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
