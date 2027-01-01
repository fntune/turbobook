# Turbobook

**One live Python kernel for your notebook, terminal, and coding agent.**

[![CI](https://github.com/fntune/turbobook/actions/workflows/ci.yml/badge.svg)](https://github.com/fntune/turbobook/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Open a Jupyter notebook and run the expensive cells once. You can then use the same variables from the Mac app, terminal, or a trusted coding agent.

**In the Mac beta**, ask which checkpoint to keep. Explore can copy the loss history to a separate Python process and plot both curves. Inspect the result, review the proposed cell, and choose whether to keep it. The example below finds the lowest validation loss at epoch 6.

[Install the stable CLI](#install) · [Try the sample](#quick-start) · [Agent guide](docs/llms.txt) · [Keyboard shortcuts](docs/keys.md)

[![Claude Code finds the minimum validation loss of 0.34 at epoch 6 in Turbobook Explore.](docs/shared-session.png)](docs/shared-session.mp4)

[Watch the 45-second recording](docs/shared-session.mp4) · [Run the checkpoint example](#investigate-a-training-run) · [Connect a remote computer](docs/runtime-connections.md)

---

## Install

The terminal app needs **Python 3.12 or later**. Use an active virtual environment, a notebook-local `.venv`, or Python on your `PATH`. Prebuilt binaries support Apple Silicon and Linux on x86-64 or ARM64.

### Quick install (macOS & Linux)

```sh
curl -fsSL https://raw.githubusercontent.com/fntune/turbobook/main/scripts/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
turbobook --version
```

The installer selects the [latest stable release](https://github.com/fntune/turbobook/releases/latest). Stable v0.2.0 includes 26 MCP tools. Version v0.3.0-beta.22 adds six Colab and Drive tools, eight [notebook branch tools](docs/notebook-branches.md) and the [agent workflow](docs/agent-workflow.md).

### Try the beta

[Download v0.3.0-beta.22](https://github.com/fntune/turbobook/releases/tag/v0.3.0-beta.22) for Apple Silicon or Linux. Use the same beta version on each SSH host. To build the beta from source, use the commands below.

> [!WARNING]
> In beta.20, use **Close** to keep a notebook branch. Reject agent requests to delete branches. An earlier request can delete newer edits. Deleting a branch after a crash can also remove work that you could still recover.
>
> **Fixed in beta.21 / beta.22:** The server now re-checks the branch's session, revision, saved file, and pending recovery state when you approve deletion, cancelling stale requests before anything is removed. See [docs/notebook-branches.md](docs/notebook-branches.md).

See [GitHub Releases](https://github.com/fntune/turbobook/releases) for published builds. The [Mac App Store build instructions](desktop/store/README.md) cover the sandboxed version with bundled Python.

### Build from source (Cargo)

Requires Rust (`rust-toolchain.toml` pins Rust `1.99.0`).

```sh
git clone https://github.com/fntune/turbobook
cd turbobook
cargo build --release --locked
# binary at ./target/release/turbobook
```

### Native Mac app (GPUI)

The Mac app in the stable v0.2.0 release has an ad hoc signature. Gatekeeper can block that download. You can build from source on Apple Silicon with Xcode.

```sh
./scripts/bundle-mac.sh
open desktop/target/bundle/Turbobook.app
```

---

## Quick start

```sh
turbobook                          # start a new scratch notebook in your terminal
turbobook analysis.tb              # open or create analysis.tb
```

To download and open a sample from any directory, run this command. It creates a new directory so it cannot replace a notebook that you already have.

```sh
( mkdir turbobook-demo && cd turbobook-demo &&
  curl -fsSLo demo.tb https://raw.githubusercontent.com/fntune/turbobook/v0.2.0/examples/demo.tb &&
  turbobook demo.tb )
```

Type `/all` at the empty prompt and press `Enter` to run the three cells in order. The sample reports a median of `13.0 ms`, a maximum of `90 ms`, and two values greater than twice the median.

Inside the inline terminal:

- **Write & run:** Type Python in the growing `┃ ` prompt and press `Ctrl+Enter` (or `Ctrl+J`) to run. Completed cells and outputs stay in normal terminal scrollback.
- **Slash commands & Overview:** Type `/` on an empty prompt (or press `Ctrl+P` anywhere) for `/run`, `/all`, `/above`, `/below`, `/restart`, `/clear`, `/md`, `/code`, `/sql`, `/dup`, `/move`, `/delete`, `/save`, `/save-clean`, `/export`, and more. Press `Ctrl+G` to toggle between inline REPL and Full-Overview TUI mode.
- **Vim & cell navigation:** Press `Esc` for Vim Normal mode, then `Ctrl+D` to navigate cells (`j`/`k` select, `Enter` edit, `a`/`b` insert below/above, `J`/`K` move, `c` duplicate, `m`/`y`/`s` Markdown/code/SQL, `x` clear output, `dd` delete).
- **Save, Save Clean & SQL:** `:w [path]` (or `:w!` to overwrite), `:w-clean` (strip outputs on disk while keeping live outputs), `:connect <name>`, `:connections`, `:schema [table]`, `:wq`, `:q`, `:q!`.
- **Direct `.ipynb` & multi-format export:** Open `.ipynb` notebooks directly (`turbobook report.ipynb`), or convert/export to `.py`, `.md`, standalone `.html`, or `.ipynb`:

```sh
turbobook import report.ipynb                             # writes report.tb
turbobook export report.tb --format html -o report.html   # exports py, md, html, or ipynb
```

- **Runtime connections:** Open a notebook and agent on another computer over SSH. See [Runtime connections](docs/runtime-connections.md).

### Connect to Google Colab

The personal Colab CLI 0.8.1 accepts CPU, GPU (`G4`, `T4`, `L4`, `A100`, `H100`) and TPU (`v5e1`, `v6e1`) requests. Availability depends on the account and region. The CLI options `V100` and `v28` require a separate REST connection that supports them. The Mac app can show Colab forms declared with `#@param` and `#@title`.

For a personal Colab account, install [uv](https://docs.astral.sh/uv/) and run these commands on the notebook host. Follow the sign-in instructions from the [Google Colab CLI](https://github.com/googlecolab/google-colab-cli). This check does not allocate a GPU.

```sh
uv tool install --python 3.13 google-colab-cli==0.8.1
colab sessions
turbobook colab auth
turbobook colab runtimes
```

The personal connection uses the CLI login in the operating system credential store. If the system has no credential store, Turbobook can use configured Google credentials. If a stored login has expired and cannot refresh, sign in again. Check the source with `turbobook colab auth` before requesting compute.

To connect to an existing runtime, run `turbobook session start train.ipynb --runtime RUNTIME_ID`. Use the ID from `turbobook colab runtimes`.

To request a new T4 GPU, run `turbobook session start train.ipynb --gpu T4`. This can use Colab compute units. If the initial connection fails, Turbobook tries to release a runtime it can identify as newly created for that request. Check `turbobook colab runtimes` if the error reports incomplete cleanup.

**Closing the notebook leaves a connected runtime active.** Save your work. Use `turbobook colab stop RUNTIME_ID` to delete the runtime you created, including its temporary files and variables. Check `turbobook colab runtimes` to confirm removal.

### Google Drive and the hardware list

The beta.22 command `turbobook colab specs` lists the hardware options supported by your installed personal Colab CLI. This command allocates no compute. A listed GPU can be unavailable when you request it.

Google Drive and the Google Cloud Colab API can return HTTP 403 even when a personal Colab runtime works. If Google requests a [quota project](https://docs.cloud.google.com/docs/quotas/set-quota-project), choose a project that you are authorized to use. Google tracks API usage and any applicable charges there. In the shell on the notebook host, replace `PROJECT_ID` with that project's ID.

```sh
export GOOGLE_CLOUD_QUOTA_PROJECT=PROJECT_ID
turbobook colab specs
turbobook drive list --limit 1
```

The setting applies to processes started from that shell. It does not change your gcloud configuration. Each API must be enabled on the project. Your account needs permission to use the project and access the requested Drive files.

To work on a Drive notebook, pass its URL to `turbobook drive open`. Start a session with the local path from the response, then use `turbobook --notebook PATH drive sync` to push changes if the Drive file still has the revision Turbobook recorded.

### Open the same live session in the Mac app

Open `analysis.tb` in `Turbobook.app` with Finder or **File → Open Notebook…**. Both interfaces attach to the same running Python interpreter and variables.

See [docs/keys.md](docs/keys.md) for the complete terminal and Mac shortcut reference.

### Investigate a training run

For this checkout, use the **beta.22** CLI and Mac app together. The stable installer does not include this workflow. Install Codex, Claude Code, Antigravity, Grok Build or [fx](https://fx.sh/) on the notebook host. Choose a Python environment with Matplotlib or prepare the [Docker sandbox](docs/agent-workflow.md#select-compute).

```sh
turbobook example checkpoints
```

1. Open `checkpoints.tb`. Open **Settings → Connections**. Sign in to your agent. Use **Set default** for Codex, Claude Code, Antigravity or Grok Build. Use **Connect** for fx.
2. Run the Python cell. Press `⌘K` in that cell. Check the agent name and choose **Explore**. Leave Turbo off.
3. Ask *Which checkpoint should I keep? Use history. Plot training and validation loss, mark the best epoch and propose one short cell for the chart. No retraining.*
4. Press `⌘↩`. In the **Agent** pane, review the request for `history` and the experiment source. Select **Allow once** for each action you approve. Check the chart. Epoch 6 has the minimum validation loss of 0.34.
5. Choose **Add cells** to save only the code. Choose **Add & Run** to save the cell and produce its live output. **Reject** leaves the notebook unchanged.

In the Mac beta, click an epoch in either chart. Use **←** and **→** to move the selection. Hold **Shift** to move the comparison point. Select a series name to hide or show the line. The Agent pane shows the latest experiment duration. [Chart controls and supported plots](docs/agent-workflow.md#compare-points-on-a-chart)

Both examples are inside the beta CLI. `turbobook example demo` creates the terminal sample. Both commands refuse to replace existing files. The Mac app also contains the two examples in `Contents/Resources`.

### Compare two experiments

Save `history` once. Start two separate notebooks from those values. Try a different selection rule in each. Compare the results side by side. Copy only the cells you want into the original notebook, then run them when ready. This is a [notebook branch](docs/notebook-branches.md). You can use it without an agent.

[Agent controls, data access, verification and limits](docs/agent-workflow.md)

### Share a session with the CLI

1. In a directory that has no `shared.tb`, open the notebook with `turbobook shared.tb`.
2. In the notebook, enter `samples = [12, 18, 42]` and press `Ctrl+J`. Leave the notebook open.
3. In a second terminal in the same directory, run the following command. It adds a cell, reads `samples`, and defines `peak` in the live session.

   ```sh
   printf 'peak = max(samples)\npeak\n' |
     turbobook --notebook shared.tb --actor agent \
       cell add --stdin --run --request-id agent-1
   ```

4. The first terminal shows the new cell and its result, `42`. Enter `peak + 1` and press `Ctrl+J` to get `43`.

To keep the notebook, press `Esc`, enter `:w`, and press `Enter`.

### Analytics

Analytics are off by default in v0.3.0-beta.22. If you opt in, PostHog counts sessions and successful notebook cell runs. A new random ID applies to each session. Use `turbobook analytics enable`, `turbobook analytics disable`, or `turbobook analytics status`. In the Mac app, go to **Settings → Privacy**. [Analytics reference](docs/analytics.md)

---

## For coding agents

Give your agent the CLI and MCP reference for your build. The [reference in this checkout](docs/llms.txt) covers v0.3.0-beta.22.

### Drive a live notebook from the CLI

Commands for live sessions print newline-delimited JSON envelopes (`{"version":1,"type":"...","data":...}`). Pass `--notebook PATH` or `--session ID` to select a session. Pass `--actor NAME` to identify the caller in run history.

```sh
# 1. Start a headless shared session (or attach to one already open in Terminal / Mac app)
turbobook session start analysis.tb

# 2. Run one saved cell, then check a copy of x in a fresh process
printf 'import math\nx = math.sqrt(1764)\nx\n' \
  | turbobook --notebook analysis.tb --actor agent cell add --stdin --run --request-id setup-1
printf 'x == 42\n' \
  | turbobook --notebook analysis.tb --actor agent eval --import x --stdin --request-id check-1

# 3. Inspect cells and save the notebook revision you inspected (requires jq)
turbobook --notebook analysis.tb cell list
state=$(turbobook --notebook analysis.tb session status --metadata --previews)
printf '%s\n' "$state" | jq .
turbobook --notebook analysis.tb save --revision "$(printf '%s\n' "$state" | jq -er '.data.revision')"

# 4. Read prior events and follow new events until Ctrl+C
turbobook --notebook analysis.tb watch --after 0
```

### Connect via MCP (`turbobook mcp`)

`turbobook mcp` exchanges JSON-RPC messages over standard input and output. Stable v0.2.0 has 26 live notebook tools. This branch has 40. Ask your installed server for its tool list with `tools/list`, then use the [agent reference for this branch](docs/llms.txt).

Create an owner-only scope file (`chmod 600`) identifying the agent actor, start or open your notebook session, and register the server in Claude Code, Codex, or any MCP client:

```sh
mkdir -p ~/.turbobook/scopes
printf '{"actor":"coding-agent"}\n' > ~/.turbobook/scopes/agent.json
chmod 600 ~/.turbobook/scopes/agent.json
turbobook session start /abs/path/to/project/analysis.tb
```

```json
{
  "mcpServers": {
    "turbobook": {
      "command": "turbobook",
      "args": [
        "mcp",
        "--project", "/abs/path/to/project",
        "--scope-file", "/Users/you/.turbobook/scopes/agent.json"
      ]
    }
  }
}
```

The Mac app connects to fx and custom ACP agents in **Settings → Connections**. Press `⌘K` for a temporary prompt over the notebook. Press `⌘↩` to send the question. Continue in **Turbobook Agent**. To move the pane, use **Settings → Appearance → Agent pane**. Managed agents have a separate [set of 16 tools](docs/agent-workflow.md#managed-tools) (availability depends on Ask, Explore, or Live mode). The external MCP configuration above gives a trusted client broader notebook access.

---

## Surfaces & architecture

Each notebook has one server and one live kernel. All clients send live runs to the server. It saves the exact cell revision first. A failed save stops the run. Local clients use a Unix socket. Remote clients use SSH.

| Surface | What it does | Entry point |
| --- | --- | --- |
| **Inline Terminal** | Scrollback-native Rust TUI with Python/SQL highlighting, Markdown cells, `Ctrl+G` Overview toggle, Vim editing, and `/` slash palette | `turbobook [file.tb\|file.ipynb]` |
| **Agent CLI** | Structured JSON commands for cells, isolated experiments, `vars`, `complete`, `connections`, `schema`, push `watch`, multi-format `export`, and `verify` | `turbobook <subcommand>` |
| **MCP Server** | Scoped tools for live project notebooks. This branch adds Colab, Drive and notebook branch tools. | `turbobook mcp --project DIR --scope-file FILE` |
| **Mac App (GPUI)** | Native macOS notebook with multi-tab projects, Google Colab GPU/TPU switcher, Drive picker/sync, `#@param` forms, Variable & Data explorers, hybrid runtime+LSP autocomplete, SQL cells, rich outputs, `_tb` widgets, and ACP agent threads | `./scripts/bundle-mac.sh` |
| **VS Code & Zed** | Run existing cells in a live Turbobook session from your editor | [VS Code](integrations/vscode/README.md) · [Zed](integrations/zed/README.md) |

---

## Documentation

- [docs/llms.txt](docs/llms.txt) — Agent reference for CLI commands, 40 MCP tools, revisions, queue pauses, and examples on this branch
- [docs/keys.md](docs/keys.md) — Terminal and Mac app keyboard shortcuts, `/` slash commands, and `:` commands
- [docs/format.md](docs/format.md) — `.tb` v1 JSON format (`code` and `markdown` cells, metadata, `.ipynb` import/export)
- [docs/native-notebook.md](docs/native-notebook.md) — Native Mac app UX, shared session model, rich outputs, and crash recovery
- [CONTRIBUTING.md](CONTRIBUTING.md) · [SECURITY.md](SECURITY.md) · [LICENSE](LICENSE)
