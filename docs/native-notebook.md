# Native Mac App & Shared Python Session

Turbobook is a local Python notebook for the terminal and macOS. The Rust inline terminal, native GPUI Mac app, agent CLI, MCP server, VS Code, and Zed can attach to the same `.tb` or `.ipynb` notebook and share one live Python 3.12+ interpreter.

---

## Install & Build

The Rust CLI and inline terminal run on **macOS and Linux** with **Python 3.12+**. The Python worker is embedded directly inside the `turbobook` binary.

```sh
# Install the latest stable CLI
curl -fsSL https://raw.githubusercontent.com/fntune/turbobook/main/scripts/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"

# Or build from source (Rust 1.99.0 via rust-toolchain.toml)
cargo build --release --locked
```

Stable v0.2.0 has 26 MCP tools. This checkout targets v0.3.0-beta.22. It adds Google Colab runtimes, Colab forms, Google Drive sync and notebook branches. It includes six additional MCP tools for Colab and Drive and eight for branches.

Build the native GPUI Mac app on Apple Silicon macOS with Xcode installed:

```sh
./scripts/bundle-mac.sh
open desktop/target/bundle/Turbobook.app
```

You can also open any `.tb` file directly from Finder. Reopening or focusing an already-open notebook raises its existing window and moves it to the top of **File → Open Recent**. The app bundle packages the shared session CLI at `Turbobook.app/Contents/Helpers/turbobook` and runs against your local Python interpreter (active virtual environment, notebook-local `.venv`, `PATH`, or an interpreter chosen from the Mac app).

---

## Mac App UX & Editing

The Mac app opens each notebook in its own window with both side panels closed, keeping focus on the cells:

- **Code & Markdown cells:**
  - Code cells show `[n]` / `[*]` execution counts and elapsed run times (`exec_ms` / `duration_ms`) in the gutter, soft-wrap dynamically to full cell height, and support Vim or Standard editing with preserved undo history (`⌘Z` / `⌘⇧Z`) across mode switches, cell switches, and live syncs.
  - Markdown cells (`type: "markdown"`) render rich Markdown previews, hide Run / `[n]` / duration chrome, enter edit mode on click or `Enter`, and return to preview on `⇧Return` (advancing to the next cell), `⌘Return`, `Ctrl+Return`, `Ctrl+D`, `Esc`, or focus blur.
  - Switch any cell between code and Markdown with the cell's **`Py` / `MD`** button, the **`…`** cell actions menu, or `m` / `c` in cell navigation mode.
  - Click the chevron beside a cell number to reduce the source to one line. Click it again to expand the source. The output stays visible. This is cell folding.
- **Cell navigation & actions:**
  - Click source to enter insert mode at the pointer. Keyboard entry starts in Vim Normal mode by default (choose **Settings → Editor → Standard** for standard Mac editing).
  - Press `Esc` in Vim Normal or Standard mode to select a whole cell. Press `?` for shortcuts. Use `⇧Return` to run and select the next cell. Use `⌘⌥Return` to inspect the result and `Esc` to return. See [Mac keyboard controls](keys.md#select-cells).
  - Every cell has a **`…`** menu with `Insert Cell Above`, `Insert Cell Below`, `Move Cell Up`, `Move Cell Down`, `Duplicate Cell`, `Convert to Markdown`/`Convert to Code`, `Run Above`, `Run Below`, `Clear Output`, `Ask Agent…`, and `Delete Cell`.
  - See [docs/keys.md](keys.md) for the complete Mac and Terminal keybinding reference.
- **Notebook branches**
  - Press `⌘⇧P` and choose **Save Checkpoint After Run…** to select inputs. After the cell succeeds, choose **Fork from Here…**. Each branch has its own tab, kernel and execution history.
  - Use **Compare Branches…** in the parent to review selected source. [Try the branch example](notebook-branches.md).
- **Kernel pill & Kernel menu:**
  - The TitleBar right cluster always displays a **kernel pill** with a live status dot (`green` ready, `accent` running, `warning` paused, `red` disconnected) and concise interpreter label.
  - Click the kernel pill for `Run All`, `Run Above`, `Run Below`, `Restart Kernel`, `Clear Outputs`, `Switch Interpreter…`, and `Session Details…`.
  - The macOS **Kernel** menu bar also provides `Run All Cells`, `Restart Kernel`, and `Clear All Outputs`.
- **Outputs, `stderr`, and ANSI tracebacks:**
  - **Copy output text** copies the text from a cell's outputs. A plot without text has its own **Copy PNG** action.
  - **Copy CSV** and **Export CSV** use the rows in the filtered table, in the displayed sort order. Clear the filter to include the full preview. An empty result exports the column names only.
  - Press Tab to reach table actions, SVG controls, JSON disclosures and checkboxes. Use Space or Return to activate a focused control. In a focused table, select a column with the arrow keys. Press `S` to cycle through descending, ascending and original order. The **Sort** button does the same for the selected column.
  - Scroll over code and results to move the notebook. Click a table or a log to scroll through its rows. When you reach either end, scrolling continues in the notebook. During a run, scroll up in the log to pause automatic scrolling. Return to the last line to follow new output.
  - `stderr` renders in its own danger-accented section (`stderr` label, red accent rail and subtle tint) with ANSI SGR color parsing.
  - Python exceptions render in red-accented error cards with ANSI SGR rendering or structured Python traceback syntax highlighting (stack frame paths, caret markers, and exception summaries).
  - The Mac app shows [interactive Matplotlib line charts](agent-workflow.md#compare-points-on-a-chart) in cells and Explore. A full-height vertical checkpoint line stays at its sample when you select another point. The app keeps the original PNG. Pandas and Polars DataFrames have interactive previews of up to 100 rows × 32 columns. See [GPUI performance and interface references](gpui-notebook.md).
  - Results from older code (`Source edited`) or a previous session (`Saved output`) are labeled clearly; open result technical details to copy the cell revision, actor, and run ID.
- **Saving & Open Recent:**
  - `⌘S` saves the shared notebook in place and publishes the current draft (`overwrite: false`).
  - `⌘⇧S` (**Save As…**) prompts macOS `NSSavePanel` and passes `overwrite: true` once you confirm replacing an existing destination.
  - **File → Open Recent** reorders whenever you open, save, focus an already-open window, or select a notebook in Project Navigator.

### Settings (`⌘,`)

**Colab** shows **Not checked** until you select **Refresh**. A successful check shows the runtime count and local check time. If the check fails, retry before you assume that a paid runtime has stopped. The accelerator and High-RAM selections configure future requests.

**Zoom In** enlarges code and the agent controls. In a small window, scroll inside the agent conversation or use Tab to reach a pending permission. The review shows what the agent requests before you choose an action.

- **Appearance:**
  - **Window translucency:** **Entire window** (default, macOS blurred background across notebook, sidebar, and toolbar; the notebook starts at 85% opacity in dark mode and 90% in light mode. The sidebars and toolbar start at 71% and 78% respectively. A manual setting from 0 to 100% applies to the entire window) or **Sidebar & toolbar only** (opaque notebook surface). macOS **Reduce Transparency** automatically makes all surfaces opaque while preserving your selection.
  - **Theme:** **System**, **Light**, or **Dark**, applied live and persisted. Dark mode uses distinct canvas (`#1c1c1e`) and chrome (`#141416`) tonal separation with subtle active-cell framing.
- **Editor:**
  - **Cell editing:** **Vim** or **Standard**.
  - **Code font size:** Adjustable from **11 px to 24 px** (default **13 px**) with `−`, `+`, and `Default`, applied live and persisted.
- **Connections**
  - Choose Codex, Claude Code, Antigravity, Grok Build or fx for new conversations. Select the agent in **⌘K** or use **+** in the Agent pane. The server detects agents on the selected host. The advanced options accept a trusted custom ACP executable and its arguments.

---

## Using an Agent in the Mac App

- Press **⌘K** to open a temporary prompt over the notebook. Share the selection or current cell. Press **Escape** to discard the prompt. Choose **Ask**, **Explore** or **Live** and send with **⌘Return**. A prompt can include a draft. Sending the prompt leaves the saved revision unchanged. Review any subsequent edits separately.
- **Project Navigator (`⌘⇧J`):** Lists project notebooks and searchable agent threads (switches to a temporary picker below 1,100 pt width). Use **File → Open Project Folder…** to pin a project root; otherwise Turbobook uses the nearest Git worktree or the notebook's parent folder.
- **Turbobook Agent and Activity (`⌘⌥B`)** share a pane with **Vars** and **Data**. The pane opens on the right by default. Select **Settings → Appearance → Agent pane → Left** to put it on the left and move Projects to the right. Below 900 points, the pane floats over the notebook. Press `Esc` to close it.
- **Explore** shows results and code proposals in the **Agent** pane. Choose **Show experiment** to inspect the source and output. **Add cells** saves only the proposed source. **Add & Run** saves and runs the new cells. Only live runs produce notebook output.
- Reopen the same saved notebook and conversation on the same server profile to review past evidence. Choose **Show saved experiment** to load a previous chart or **Inspect run** to read its source and output. You can change compute, for example from Colab to local Python. These controls read private records without starting a kernel. Each record can contain up to 16 MiB. Copies at other paths, missing records and results from earlier builds without saved evidence can be unavailable. The shared notebook contains no experiment records.
- The host stores private conversation files. If saving a reply fails, a recovery copy can preserve it. Reopen the thread to check the recorded response before resending a prompt.

---

## Shared Sessions, Editors & Agents

An ordinary editor session exits with its last editor. Starting a hosted agent turn makes the session persistent. Remote notebooks and sessions opened with `turbobook session start` also stay active after disconnect. Stop the session on the host when you finish.

### Terminal, CLI & MCP

- **Inline terminal:** Run `turbobook analysis.tb` to share the exact same kernel in your terminal with real-time delta synchronization, Markdown cells, syntax highlighting, and the `/` command palette.
- **Agent CLI and MCP server:** Commands for live sessions return newline-delimited JSON. Start the MCP server with `turbobook mcp --project DIR --scope-file FILE`. It advertises 40 tools on this branch. [CLI and MCP reference](llms.txt)

Watch the [45-second checkpoint investigation](shared-session.mp4). Follow the [agent workflow](agent-workflow.md) or [share a session with the CLI](../README.md#share-a-session-with-the-cli).

### VS Code & Zed

Open a notebook in the Mac app or start a headless session with `turbobook session start analysis.tb`:

- [VS Code live notebook adapter](../integrations/vscode/README.md) — open **Turbobook: Open Live Notebook** and run existing cells against the shared interpreter.
- [Zed task integration](../integrations/zed/README.md) — run **Turbobook: Run Existing Cell** by cell number or stable ID (`--json` supported on the helper script).

If VS Code or Zed cannot locate the Rust CLI on `PATH`, point it at `Turbobook.app/Contents/Helpers/turbobook` (macOS) or your installed `turbobook` binary.

---

## Sync Architecture & Crash Recovery

- **Snapshot + delta streaming:** Both the Mac app and inline terminal subscribe over a local Unix socket (`Subscribe`). The initial frame delivers the full notebook projection and event cursor; subsequent frames stream per-cell and per-run deltas. Reconnecting at a known cursor replays missed events, and gaps resync cleanly from a fresh projection.
- **Lazy chunked outputs:** Cell and run metadata carry output counts and owner handles (`OutputRange`). Large text, table previews, and PNG payloads are fetched on demand in bounded chunks (`64 KiB`) so edits and syncs stay fast.
- **Write-ahead recovery log:** Unsaved edits, drafts, and run transitions are durably recorded in a private local WAL (`~/.turbobook/recovery/`, overridable with `TURBOBOOK_STATE_DIR`) with periodic compaction. Restoring after an interruption starts a fresh Python kernel with an empty queue, surfaces any **Recovered Drafts**, and flags interrupted-in-flight runs as `unknown` so you can verify side effects before rerunning.

---

## Development & Verification

To capture a new demo, follow the [checkpoint example](agent-workflow.md#use-the-checkpoint-example) with both Turbo switches off. Capture only the notebook window. Include the request for history, the experiment, its chart and the approved live cell. Save the 45-second recording and its preview in this directory.

To update the standalone terminal screenshot, run `scripts/hero.sh` with tmux and Python available. [Terminal screenshot](hero.svg)

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked
python3 -m pytest runtime/tests tests
cargo test --locked --manifest-path desktop/Cargo.toml
```

To check fx with a real model, sign in and prepare the sandbox. The test sends synthetic checkpoint data to the configured provider.

```sh
cargo test --locked --test fx_acceptance checkpoint_in_an_isolated_kernel -- --ignored
```

For Mac desktop reply-recovery verification:

- [Headless reply recovery checks](../scripts/desktop/README.md#on-a-mac-that-is-in-use) (safe on a Mac in use)
- [Signed-package desktop checks](../scripts/desktop/README.md#on-a-dedicated-mac-test-desktop) (dedicated test desktop)

The inline terminal interaction is inspired by [fx](https://github.com/vercel-labs/fx). Turbobook is MIT licensed.
