import { execFile } from "node:child_process";
import { randomUUID } from "node:crypto";
import { promisify } from "node:util";
import { z } from "zod";

const output = z.object({
  type: z.string(),
  data: z.record(z.string(), z.string()).optional(),
  text: z.string().optional(),
  traceback: z.array(z.string()).optional(),
});

export const cellIdentity = z.object({
  id: z.string().min(1),
  revision: z.number().int().positive(),
});

const outputRange = z.object({ count: z.number().int().nonnegative() });

export const notebookMetadata = z.object({
  id: z.string().regex(/^[a-f0-9]{32}$/),
  path: z.string(),
  cells: z.array(cellIdentity.extend({
    source: z.string(),
    outputs: outputRange,
  })),
});

const run = z.object({
  id: z.string(),
  cell: z.string(),
  revision: z.number().int().positive(),
  outcome: z.enum(["succeeded", "failed", "interrupted", "canceled", "unknown"]).nullable(),
  outputs: outputRange,
});

const outputPreview = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("complete"), output }),
  z.object({ kind: z.literal("reference"), text: z.string() }),
]);

const response = z.discriminatedUnion("type", [
  z.object({ version: z.literal(1), type: z.literal("notebook_metadata"), data: notebookMetadata }),
  z.object({
    version: z.literal(1),
    type: z.literal("run_state"),
    data: z.object({
      run,
      pause: z.object({ id: z.string(), reason: z.string() }).nullable(),
    }),
  }),
  z.object({
    version: z.literal(1),
    type: z.literal("run_preview"),
    data: z.object({ count: z.number().int().nonnegative(), outputs: z.array(outputPreview) }),
  }),
  z.object({
    version: z.literal(1),
    type: z.literal("error"),
    data: z.object({ code: z.string(), message: z.string() }),
  }),
]);

export type Output = z.infer<typeof output>;
export type NotebookMetadata = z.infer<typeof notebookMetadata>;
type CellIdentity = z.infer<typeof cellIdentity>;
type Selection = { notebook: string } | { session: string };

export class Cli {
  constructor(private readonly executable: string) {}

  async status(selection: Selection): Promise<NotebookMetadata> {
    const reply = await this.request(selection, ["session", "status", "--metadata"]);
    if (reply.type !== "notebook_metadata") {
      throw new Error(`Expected Turbobook notebook metadata. Received ${reply.type}.`);
    }
    return reply.data;
  }

  async run(session: string, { id, revision }: CellIdentity) {
    const reply = await this.request({ session }, [
      "cell", "run", id, "--revision", String(revision), "--request-id", randomUUID(), "--metadata",
    ]);
    if (reply.type !== "run_state" || reply.data.run.cell !== id || reply.data.run.revision !== revision) {
      throw new Error("Turbobook returned a result for a different cell or revision.");
    }
    return reply.data;
  }

  async preview(session: string, run: string) {
    const reply = await this.request({ session }, ["run", "preview", run]);
    if (reply.type !== "run_preview") {
      throw new Error(`Expected a Turbobook run preview. Received ${reply.type}.`);
    }
    return reply.data;
  }

  private async request(selection: Selection, command: string[]) {
    const target = "notebook" in selection
      ? ["--notebook", selection.notebook]
      : ["--session", selection.session];
    const result = await promisify(execFile)(
      this.executable,
      ["--actor", "vscode", ...target, ...command],
      { encoding: "utf8", maxBuffer: 64 * 1024 * 1024 },
    ).catch((error: unknown) => {
      const completed = z.object({ code: z.number(), stdout: z.string() }).safeParse(error);
      if (completed.success && completed.data.stdout.trim()) {
        return completed.data;
      }
      throw error;
    });
    const reply = response.parse(JSON.parse(result.stdout));
    if (reply.type === "error") {
      throw new Error(`${reply.data.message} (${reply.data.code})`);
    }
    return reply;
  }
}
