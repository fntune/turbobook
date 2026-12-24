import { execFileSync } from "node:child_process";
import { copyFileSync, existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const directory = mkdtempSync(join(process.platform === "darwin" ? "/tmp" : tmpdir(), "tb-vscode-"));
const extension = resolve(".");
const binary = resolve(process.env.TURBOBOOK_TEST_BINARY ?? "../../target/debug/turbobook");
const notebook = join(directory, "check.tb");
const proof = join(directory, "proof.json");
const env = {
  ...process.env,
  TURBOBOOK_RUNTIME_DIR: join(directory, "sock"),
  TURBOBOOK_STATE_DIR: join(directory, "state"),
  TURBOBOOK_TEST_BINARY: binary,
  TURBOBOOK_TEST_NOTEBOOK: notebook,
  TURBOBOOK_TEST_CELL_ID: "counter",
  TURBOBOOK_TEST_SAVED_CELL_ID: "saved",
  TURBOBOOK_TEST_PROOF: proof,
};
const cli = (args) => execFileSync(binary, args, { env, encoding: "utf8", timeout: 20000 });

try {
  if (!existsSync(binary)) {
    throw new Error(`Build the Turbobook CLI first or set TURBOBOOK_TEST_BINARY. Expected ${binary}`);
  }
  env.TURBOBOOK_TEST_PYTHON ??= execFileSync("python", ["-c", "import sys; sys.stdout.write(sys.executable)"], {
    encoding: "utf8",
  });
  writeFileSync(notebook, JSON.stringify({
    version: 1,
    cells: [
      { id: "setup", type: "code", source: "x = 41", outputs: [], meta: {} },
      { id: "counter", type: "code", source: "x += 1\nx", outputs: [], meta: {} },
      {
        id: "saved",
        type: "code",
        source: "6 * 7",
        outputs: [{ type: "execute_result", text: "Saved preview from disk" }],
        meta: {},
      },
    ],
  }));
  cli(["session", "start", notebook, "--metadata", "--python", env.TURBOBOOK_TEST_PYTHON]);
  cli(["--notebook", notebook, "cell", "run", "setup", "--revision", "1", "--request-id", "setup", "--metadata"]);
  execFileSync(process.env.TURBOBOOK_TEST_CODE ?? "code", [
    "--wait",
    "--user-data-dir", join(directory, "profile"),
    "--disable-extensions",
    `--extensionDevelopmentPath=${extension}`,
    `--extensionTestsPath=${join(extension, "dist", "smoke.js")}`,
  ], { env, stdio: "inherit", timeout: 120000 });
  const result = JSON.parse(readFileSync(proof, "utf8"));
  if (!result.savedRevisionVerified || !result.savedPreview || !result.refreshed || !result.refreshOrdering || !result.staleRunRejected || !result.restartIsolated) {
    throw new Error("The VS Code smoke test did not verify every acceptance check.");
  }
  if (process.env.TURBOBOOK_TEST_PROOF) {
    copyFileSync(proof, resolve(process.env.TURBOBOOK_TEST_PROOF));
  }
  process.stdout.write(`VS Code ${result.vscodeVersion}: notebook smoke passed.\n`);
} finally {
  if (existsSync(env.TURBOBOOK_RUNTIME_DIR)) {
    const sessions = JSON.parse(cli(["session", "list"])).data;
    for (const session of sessions) {
      cli(["--session", session.id, "session", "stop", "--force"]);
    }
  }
  rmSync(directory, { recursive: true, force: true });
}
