# turbobook

**Local Python notebooks for your terminal, your Mac, and your coding agents — backed by one shared live Python session.**

[![CI](https://github.com/fntune/turbobook/actions/workflows/ci.yml/badge.svg)](https://github.com/fntune/turbobook/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

`turbobook` is a native Rust CLI and inline terminal notebook (inspired by [fx](https://github.com/vercel-labs/fx)), paired with a native macOS GPUI app and a local session daemon. Completed cells stream directly into your terminal scrollback while the active prompt grows inline with syntax highlighting, Vim motions, Markdown & SQL cells, `Ctrl+G` Overview mode, and a `/` slash command palette. Open the same `.tb` or `.ipynb` file in the terminal, Mac app, CLI, MCP client, VS Code, or Zed and share one live Python kernel.

![turbobook inline terminal notebook with a rendered Markdown cell, executed Python cells with timing badges, and a syntax-highlighted inline prompt](./docs/hero.svg)

*Live capture of the Rust inline terminal: rendered Markdown (`Md [1]`), syntax-highlighted Python cells (`In [2]:`, `In [3]:`) with stdout, `Out [3]:`, and execution timings in scrollback, and an active `┃ ` prompt below.*

---

## Install

Requires **Python 3.12+** (active virtual environment, notebook-local `.venv`, or `PATH`) on **macOS or Linux**. The Python worker is embedded directly inside the single `turbobook` binary.

### Quick install (macOS & Linux)

```sh
curl -fsSL https://raw.githubusercontent.com/fntune/turbobook/main/scripts/install.sh | sh
```

### Build from source (Cargo)

Requires Rust (`rust-toolchain.toml` pins Rust `1.99.0`).

```sh
git clone https://github.com/fntune/turbobook
cd turbobook
cargo build --release --locked
# binary at ./target/release/turbobook
```

### Native Mac app (GPUI)

Download the prebuilt Apple Silicon `Turbobook-*.app.zip` from [GitHub Releases](https://github.com/fntune/turbobook/releases/latest), or build from source (requires Apple Silicon macOS with Xcode):

```sh
./scripts/bundle-mac.sh
open desktop/target/bundle/Turbobook.app
```

---

## Quick start

```sh
turbobook                          # start a new scratch notebook in your terminal
turbobook examples/demo.tb         # open an existing .tb notebook
turbobook analysis.tb              # open or create analysis.tb
```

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

- **Google Colab GPUs/TPUs & Google Drive:** Attach any live notebook to a remote Google Colab CPU, GPU (`T4`, `L4`, `A100`, `H100`), or TPU (`v5e1`) runtime, render `#@param`/`#@title` form cells natively, and open/sync Google Drive `.ipynb` files:

```sh
turbobook colab auth                                         # detects google-colab-cli, gcloud ADC, or OAuth
turbobook session start train.ipynb --gpu T4                 # run cells on a remote Colab T4 GPU
turbobook drive open "https://colab.research.google.com/drive/<ID>"
turbobook drive sync                                         # conflict-checked push/pull with Google Drive
```

- **Open the same live session in the Mac app:** Open `analysis.tb` in `Turbobook.app` (or via Finder / **File → Open Notebook…**). Both surfaces attach to the same running Python interpreter and variables in real time.

See [docs/keys.md](docs/keys.md) for the complete terminal and Mac shortcut reference.

---

## For coding agents

Point your agent at **[`docs/llms.txt`](docs/llms.txt)** (or fetch `https://raw.githubusercontent.com/fntune/turbobook/main/docs/llms.txt`) for the complete, self-contained CLI, MCP, revision, and queue specification.

### Drive a live notebook from the CLI

Every `turbobook` subcommand prints newline-delimited JSON envelopes (`{"version":1,"type":"...","data":...}`) by default — no `--json` flag needed. Pass `--notebook PATH` or `--session ID` to target a session and `--actor NAME` to tag run history.

```sh
# 1. Start a headless shared session (or attach to one already open in Terminal / Mac app)
turbobook session start analysis.tb

# 2. Add and run a code cell, or run scratch code without modifying cells
printf 'import math\nx = math.sqrt(1764)\nx\n' \
  | turbobook --notebook analysis.tb --actor agent cell add --stdin --run --request-id setup-1
printf 'x == 42\n' \
  | turbobook --notebook analysis.tb --actor agent eval --stdin --request-id check-1

# 3. Inspect cells, stream live events, check runs, and save
turbobook --notebook analysis.tb cell list
turbobook --notebook analysis.tb session status --metadata --previews
turbobook --notebook analysis.tb watch --after 0
turbobook --notebook analysis.tb save --revision <N>
```

### Connect via MCP (`turbobook mcp`)

`turbobook mcp` exposes **32 live notebook tools** (`read_notebook`, `add_cell`, `edit_cell`, `delete_cell`, `run_cell`, `run_scratch`, `get_run`, `get_edit`, `restart_kernel`, `restart_and_run_all`, `clear_outputs`, `run_all`, `run_above`, `run_below`, `move_cell`, `duplicate_cell`, `set_cell_type`, `split_cell`, `merge_cells`, `set_cell_collapsed`, `set_sql_meta`, `undo_structure`, `redo_structure`, `variables`, `connections`, `schema`, `colab_status`, `colab_runtimes`, `switch_backend`, `colab_upload`, `colab_download`, `drive_sync`) over stdio JSON-RPC.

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

The Mac app also runs local ACP coding agents directly inside notebooks (**Settings → Local Agent**, `⌘K` inline or **Threads** in the right panel) and manages scoped turn leases automatically.

---

## Surfaces & architecture

All surfaces talk over a local Unix socket to one session daemon per notebook, with an embedded Python 3.12+ worker and atomic `.tb` JSON persistence.

| Surface | What it does | Entry point |
| --- | --- | --- |
| **Inline Terminal** | Scrollback-native Rust TUI with Python/SQL highlighting, Markdown cells, `Ctrl+G` Overview toggle, Vim editing, and `/` slash palette | `turbobook [file.tb\|file.ipynb]` |
| **Agent CLI** | Structured JSON commands for cells, scratch eval, `vars`, `complete`, `connections`, `schema`, push `watch`, multi-format `export`, and `verify` | `turbobook <subcommand>` |
| **MCP Server** | 32 scoped JSON-RPC stdio tools over live project notebooks, Colab runtimes, and Drive sync | `turbobook mcp --project DIR --scope-file FILE` |
| **Mac App (GPUI)** | Native macOS notebook with multi-tab projects, Google Colab GPU/TPU switcher, Drive picker/sync, `#@param` forms, Variable & Data explorers, hybrid runtime+LSP autocomplete, SQL cells, rich outputs, `_tb` widgets, and ACP agent threads | `./scripts/bundle-mac.sh` |
| **VS Code & Zed** | Run existing cells in a live Turbobook session from your editor | [VS Code](integrations/vscode/README.md) · [Zed](integrations/zed/README.md) |

---

## Documentation

- [docs/llms.txt](docs/llms.txt) — Complete agent reference (CLI, 16 MCP tools, revisions, queue pauses, recipes)
- [docs/keys.md](docs/keys.md) — Terminal and Mac app keyboard shortcuts, `/` slash commands, and `:` commands
- [docs/format.md](docs/format.md) — `.tb` v1 JSON format (`code` and `markdown` cells, metadata, `.ipynb` import/export)
- [docs/native-notebook.md](docs/native-notebook.md) — Native Mac app UX, shared session model, rich outputs, and crash recovery
- [CONTRIBUTING.md](CONTRIBUTING.md) · [SECURITY.md](SECURITY.md) · [LICENSE](LICENSE)
