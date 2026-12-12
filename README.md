# turbobook

**Local Python notebooks for your terminal, your Mac, and your coding agents. Each open notebook has one live Python session.**

[![CI](https://github.com/fntune/turbobook/actions/workflows/ci.yml/badge.svg)](https://github.com/fntune/turbobook/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

`turbobook` is a native Rust CLI and inline terminal notebook (inspired by [fx](https://github.com/vercel-labs/fx)), paired with a native macOS GPUI app and a local session daemon. Completed cells stream directly into your terminal scrollback while the active prompt grows inline with syntax highlighting, Vim motions, Markdown & SQL cells, `Ctrl+G` Overview mode, and a `/` slash command palette. Open the same `.tb` or `.ipynb` file in the terminal, Mac app, CLI, MCP client, VS Code, or Zed and share one live Python kernel.

[![The notebook terminal and agent CLI show the result 42 from the same live Python session.](docs/shared-session.png)](docs/shared-session.mp4)

[Watch the 45-second recording](docs/shared-session.mp4) · [Run the same steps](#share-a-session-with-the-cli)

---

## Install

Requires **Python 3.12+** (active virtual environment, notebook-local `.venv`, or `PATH`) on **macOS or Linux**. The Python worker is embedded directly inside the single `turbobook` binary.

### Quick install (macOS & Linux)

```sh
curl -fsSL https://raw.githubusercontent.com/fntune/turbobook/main/scripts/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
turbobook --version
```

The installer selects the [latest stable release](https://github.com/fntune/turbobook/releases/latest). Stable v0.2.0 includes 26 MCP tools. The source on this branch targets v0.3.0-beta.1 and adds six Colab and Drive tools. Build this branch from source to use those features.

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

- **Google Colab and Google Drive (v0.3.0-beta.1 source):** Attach a live notebook to a remote Colab CPU, GPU (`T4`, `L4`, `A100`, `H100`), or TPU (`v5e1`, `v6e1`, `v28`). The Mac app can show Colab forms declared with `#@param` and `#@title`. Open and sync Google Drive `.ipynb` files with the CLI or Mac app.

To sign in for the first time, install [uv](https://docs.astral.sh/uv/) and run the first command in your terminal. Follow the Google sign-in instructions from the [Colab CLI](https://github.com/googlecolab/google-colab-cli). These commands list sessions and check access without starting a GPU.

```sh
uvx --from google-colab-cli colab sessions
turbobook colab auth
turbobook colab runtimes
```

To request a remote T4 GPU, run `turbobook session start train.ipynb --gpu T4`. This can use Colab compute units.

To work on a Drive notebook, pass its URL to `turbobook drive open`. Start a session with the local path from the response, then use `turbobook --notebook PATH drive sync` to push changes if the Drive file still has the revision Turbobook recorded.

- **Open the same live session in the Mac app:** Open `analysis.tb` in `Turbobook.app` (or via Finder / **File → Open Notebook…**). Both surfaces attach to the same running Python interpreter and variables in real time.

See [docs/keys.md](docs/keys.md) for the complete terminal and Mac shortcut reference.

### Share a session with the CLI

1. In a directory that has no `shared.tb`, open the notebook with `turbobook shared.tb`.
2. In the notebook, enter `samples = [12, 18, 42]` and press `Ctrl+J`. Leave the notebook open.
3. In a second terminal in the same directory, run the following command. It adds a cell, reads `samples`, and defines `peak` in the live session. The optional `jq` filter in the recording shows only the outcome and result.

   ```sh
   printf 'peak = max(samples)\npeak\n' |
     turbobook --notebook shared.tb --actor agent \
       cell add --stdin --run --request-id agent-1
   ```

4. The first terminal shows the new cell and its result, `42`. Enter `peak + 1` and press `Ctrl+J` to get `43`.

To keep the notebook, press `Esc`, enter `:w`, and press `Enter`.

### Analytics

Analytics are off by default in v0.3.0-beta.1. If you opt in, PostHog counts sessions and successful notebook cell runs. A new random ID applies to each session. Use `turbobook analytics enable`, `turbobook analytics disable`, or `turbobook analytics status`. In the Mac app, go to **Settings → Privacy**. [Analytics reference](docs/analytics.md)

---

## For coding agents

Give your agent the CLI and MCP reference for your build. The [reference in this checkout](docs/llms.txt) covers v0.3.0-beta.1.

### Drive a live notebook from the CLI

Commands for live sessions print newline-delimited JSON envelopes (`{"version":1,"type":"...","data":...}`). Pass `--notebook PATH` or `--session ID` to select a session. Pass `--actor NAME` to identify the caller in run history.

```sh
# 1. Start a headless shared session (or attach to one already open in Terminal / Mac app)
turbobook session start analysis.tb

# 2. Add and run a code cell, or run scratch code without modifying cells
printf 'import math\nx = math.sqrt(1764)\nx\n' \
  | turbobook --notebook analysis.tb --actor agent cell add --stdin --run --request-id setup-1
printf 'x == 42\n' \
  | turbobook --notebook analysis.tb --actor agent eval --stdin --request-id check-1

# 3. Inspect cells and save the notebook revision you inspected (requires jq)
turbobook --notebook analysis.tb cell list
state=$(turbobook --notebook analysis.tb session status --metadata --previews)
printf '%s\n' "$state" | jq .
turbobook --notebook analysis.tb save --revision "$(printf '%s\n' "$state" | jq -er '.data.revision')"

# 4. Read prior events and follow new events until Ctrl+C
turbobook --notebook analysis.tb watch --after 0
```

### Connect via MCP (`turbobook mcp`)

`turbobook mcp` exchanges JSON-RPC messages over standard input and output. Stable v0.2.0 has 26 live notebook tools. This branch has 32. Ask your installed server for its tool list with `tools/list`, then use the [agent reference for this branch](docs/llms.txt).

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
| **MCP Server** | Scoped tools for live project notebooks. This branch adds Colab runtime and Drive sync tools. | `turbobook mcp --project DIR --scope-file FILE` |
| **Mac App (GPUI)** | Native macOS notebook with multi-tab projects, Google Colab GPU/TPU switcher, Drive picker/sync, `#@param` forms, Variable & Data explorers, hybrid runtime+LSP autocomplete, SQL cells, rich outputs, `_tb` widgets, and ACP agent threads | `./scripts/bundle-mac.sh` |
| **VS Code & Zed** | Run existing cells in a live Turbobook session from your editor | [VS Code](integrations/vscode/README.md) · [Zed](integrations/zed/README.md) |

---

## Documentation

- [docs/llms.txt](docs/llms.txt) — Agent reference for CLI commands, 32 MCP tools, revisions, queue pauses, and examples on this branch
- [docs/keys.md](docs/keys.md) — Terminal and Mac app keyboard shortcuts, `/` slash commands, and `:` commands
- [docs/format.md](docs/format.md) — `.tb` v1 JSON format (`code` and `markdown` cells, metadata, `.ipynb` import/export)
- [docs/native-notebook.md](docs/native-notebook.md) — Native Mac app UX, shared session model, rich outputs, and crash recovery
- [CONTRIBUTING.md](CONTRIBUTING.md) · [SECURITY.md](SECURITY.md) · [LICENSE](LICENSE)
