import { execFile } from "node:child_process";
import { randomUUID } from "node:crypto";
import { promisify } from "node:util";
import { z } from "zod";

const output = z.object({
  type: z.string(),
  name: z.string().optional(),
  data: z.record(z.string(), z.string()).optional(),
  text: z.string().optional(),
  traceback: z.array(z.string()).optional(),
});

export const cellKind = z.enum(["code", "markdown", "sql"]).default("code");

export const cellIdentity = z.object({
  id: z.string().min(1),
  revision: z.number().int().positive(),
});

const outputPreview = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("complete"), output }),
  z.object({ kind: z.literal("reference"), text: z.string() }),
]);

const outputRange = z.object({ count: z.number().int().nonnegative() });

export const notebookMetadata = z.object({
  id: z.string().regex(/^[a-f0-9]{32}$/),
  path: z.string(),
  cells: z.array(cellIdentity.extend({
    type: cellKind,
    source: z.string(),
    outputs: outputRange,
    preview: z.array(outputPreview).optional(),
  })),
});

const runOutcome = z.enum(["succeeded", "failed", "interrupted", "canceled", "unknown"]).nullable();
const pauseState = z.object({ id: z.string(), reason: z.string() }).nullable();

const runStatus = z.object({
  id: z.string(),
  cell: z.string().nullable(),
  revision: z.number().int().positive().nullable(),
  started: z.boolean().optional(),
  outcome: runOutcome,
  outputs: outputRange,
});

const waitedRun = z.object({
  id: z.string(),
  cell: z.string().nullable(),
  revision: z.number().int().positive().nullable(),
  started: z.boolean().optional(),
  outcome: runOutcome,
  outputs: z.array(z.unknown()),
});

const response = z.discriminatedUnion("type", [
  z.object({ version: z.literal(1), type: z.literal("notebook_metadata"), data: notebookMetadata }),
  z.object({
    version: z.literal(1),
    type: z.literal("run_state"),
    data: z.object({
      run: runStatus,
      pause: pauseState,
    }),
  }),
  z.object({
    version: z.literal(1),
    type: z.literal("run"),
    data: z.object({
      run: waitedRun,
      pause: pauseState,
    }),
  }),
  z.object({
    version: z.literal(1),
    type: z.literal("run_preview"),
    data: z.object({ count: z.number().int().nonnegative(), outputs: z.array(outputPreview) }),
  }),
  z.object({
    version: z.literal(1),
    type: z.literal("ok"),
    data: z.null().optional(),
  }),
  z.object({
    version: z.literal(1),
    type: z.literal("error"),
    data: z.object({ code: z.string(), message: z.string(), cause: z.string().optional() }),
  }),
]);

export type CellKind = z.infer<typeof cellKind>;
export type Output = z.infer<typeof output>;
export type OutputPreview = z.infer<typeof outputPreview>;
export type NotebookMetadata = z.infer<typeof notebookMetadata>;
export type RunStateResult = {
  run: z.infer<typeof runStatus>;
  pause: z.infer<typeof pauseState>;
};
type CellIdentity = z.infer<typeof cellIdentity>;
type Selection = { notebook: string } | { session: string };

export type CliErrorKind =
  | "source_changed"
  | "cell_missing"
  | "session_unavailable"
  | "run_not_waiting"
  | "run_not_active"
  | "aborted"
  | "other";

export class CliError extends Error {
  constructor(
    message: string,
    readonly kind: CliErrorKind,
    cause?: unknown,
  ) {
    super(message, { cause });
  }
}

export class Cli {
  constructor(private readonly executable: string) {}

  async status(selection: Selection, { previews = false } = {}): Promise<NotebookMetadata> {
    const reply = await this.request(selection, [
      "session", "status", "--metadata", ...(previews ? ["--previews"] : []),
    ]);
    if (reply.type !== "notebook_metadata") {
      throw new CliError("Could not read the live notebook.", "other", reply.type);
    }
    return reply.data;
  }

  async run(session: string, { id, revision }: CellIdentity): Promise<RunStateResult> {
    const reply = await this.request({ session }, [
      "cell", "run", "--revision", String(revision), "--request-id", randomUUID(), "--metadata", "--", id,
    ]);
    if (reply.type !== "run_state" || reply.data.run.cell !== id || reply.data.run.revision !== revision) {
      throw new CliError("Could not confirm the result for this cell.", "other", reply.type);
    }
    return reply.data;
  }

  async submit(session: string, { id, revision }: CellIdentity): Promise<RunStateResult> {
    const reply = await this.request({ session }, [
      "cell", "run", "--revision", String(revision), "--request-id", randomUUID(), "--metadata", "--detach", "--", id,
    ]);
    if (reply.type !== "run_state" || reply.data.run.cell !== id || reply.data.run.revision !== revision) {
      throw new CliError("Could not confirm the submitted run for this cell.", "other", reply.type);
    }
    return reply.data;
  }

  async wait(session: string, runId: string, signal?: AbortSignal): Promise<RunStateResult> {
    const reply = await this.request({ session }, ["run", "wait", runId], { signal });
    if (reply.type !== "run" || reply.data.run.id !== runId) {
      throw new CliError("Could not confirm the result for this cell.", "other", reply.type);
    }
    return {
      run: {
        id: reply.data.run.id,
        cell: reply.data.run.cell,
        revision: reply.data.run.revision,
        started: reply.data.run.started,
        outcome: reply.data.run.outcome,
        outputs: { count: reply.data.run.outputs.length },
      },
      pause: reply.data.pause,
    };
  }

  async stopRun(session: string, runId: string, started = false): Promise<void> {
    const first: "cancel" | "interrupt" = started ? "interrupt" : "cancel";
    const second: "cancel" | "interrupt" = started ? "cancel" : "interrupt";
    const call = async (op: "cancel" | "interrupt") => {
      const reply = await this.request({ session }, ["run", op, runId]);
      if (reply.type !== "ok") {
        throw new CliError("Could not stop the cell run.", "other", reply.type);
      }
    };
    try {
      await call(first);
    } catch (error) {
      if (!(error instanceof CliError) || (error.kind !== "run_not_waiting" && error.kind !== "run_not_active")) {
        throw error;
      }
      try {
        await call(second);
      } catch (retryError) {
        if (
          retryError instanceof CliError
          && (retryError.kind === "run_not_waiting" || retryError.kind === "run_not_active")
        ) {
          return;
        }
        throw retryError;
      }
    }
  }

  async preview(session: string, run: string) {
    const reply = await this.request({ session }, ["run", "preview", run]);
    if (reply.type !== "run_preview") {
      throw new CliError("Could not read the result preview.", "other", reply.type);
    }
    return reply.data;
  }

  private async request(selection: Selection, command: string[], options?: { signal?: AbortSignal }) {
    const target = "notebook" in selection
      ? ["--notebook", selection.notebook]
      : ["--session", selection.session];
    const result = await promisify(execFile)(
      this.executable,
      ["--actor", "vscode", ...target, ...command],
      { encoding: "utf8", maxBuffer: 64 * 1024 * 1024, signal: options?.signal },
    ).catch((error: unknown) => {
      if (
        options?.signal?.aborted
        || (error instanceof Error && (error.name === "AbortError" || ("code" in error && error.code === "ABORT_ERR")))
      ) {
        throw new CliError("Request aborted.", "aborted", error);
      }
      if (error instanceof Error && "code" in error && error.code === "ENOENT") {
        throw new CliError("Turbobook CLI not found. Check the turbobook.executable setting.", "other", error);
      }
      const completed = z.object({ code: z.number(), stdout: z.string() }).safeParse(error);
      if (completed.success && completed.data.stdout.trim()) {
        return completed.data;
      }
      throw new CliError("Could not contact Turbobook. Check the CLI setting and try again.", "other", error);
    });
    let value: unknown;
    try {
      value = JSON.parse(result.stdout);
    } catch (error) {
      throw new CliError("Could not read the reply from Turbobook. Check the CLI version.", "other", error);
    }
    const parsed = response.safeParse(value);
    if (!parsed.success) {
      throw new CliError("Could not read the reply from Turbobook. Check the CLI version.", "other", parsed.error);
    }
    const reply = parsed.data;
    if (reply.type === "error") {
      throw this.refusal(reply.data, command);
    }
    return reply;
  }

  private refusal(
    detail: { code: string; message: string; cause?: string },
    [group, operation]: string[],
  ): CliError {
    const { code, cause, message } = detail;
    if (group === "cell" && operation === "run") {
      if (cause === "cell_changed" || (code === "conflict" && /^cell revision is \d+, expected \d+$/.test(message))) {
        return new CliError("This cell changed in Turbobook. Refresh before running it.", "source_changed", detail);
      }
      if (code === "not_found" && message === "cell not found") {
        return new CliError("This cell was deleted in Turbobook. Refresh to see the current notebook.", "cell_missing", detail);
      }
    }
    if (group === "run" && operation === "cancel" && code === "conflict" && message === "run is not waiting") {
      return new CliError("This run is no longer waiting in the queue.", "run_not_waiting", detail);
    }
    if (group === "run" && operation === "interrupt" && code === "conflict" && message === "run is not active") {
      return new CliError("This run is no longer active.", "run_not_active", detail);
    }
    if (code === "cli_error" && (
      /^no live session(s| for )/.test(message)
      || /^session [a-f0-9]{32} is unavailable$/.test(message)
      || message === "session ended before sending a reply"
    )) {
      return new CliError("The Python session is unavailable. Open the Live Notebook again.", "session_unavailable", detail);
    }
    if (code === "invalid_arguments" && message.includes("--previews")) {
      return new CliError("Update the Turbobook CLI to view this Live Notebook.", "other", detail);
    }
    return new CliError("Turbobook could not complete the request. See the Turbobook Output panel for details.", "other", detail);
  }
}
