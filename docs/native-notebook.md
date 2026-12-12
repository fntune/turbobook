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

Stable v0.2.0 has 26 MCP tools. This checkout targets v0.3.0-beta.1 and adds Google Colab runtimes, Colab forms, Google Drive sync, and six MCP tools for those features.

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
  - Switch any cell between code and Markdown with the cell's **`Py` / `MD`** button, the **`…`** cell actions menu, or `m` / `y` in cell navigation mode.
- **Cell navigation & actions:**
  - Click source to enter insert mode at the pointer. Keyboard entry starts in Vim Normal mode by default (choose **Settings → Editor → Standard** for standard Mac editing).
  - Press `Ctrl+D` (in Normal or Standard mode) or click a cell gutter to enter cell navigation mode: `j`/`k` (Vim) or `Up`/`Down` to select, `Enter` to edit, `a`/`b` to insert below/above, `dd` to delete, `Shift+K`/`Shift+J` or `Option+Up`/`Option+Down` to move up/down, `⌘⇧D` to duplicate, and `m`/`y` to switch Markdown/code.
  - Every cell has a **`…`** menu with `Insert Cell Above`, `Insert Cell Below`, `Move Cell Up`, `Move Cell Down`, `Duplicate Cell`, `Convert to Markdown`/`Convert to Code`, `Run Above`, `Run Below`, `Clear Output`, `Ask Agent…`, and `Delete Cell`.
  - See [docs/keys.md](keys.md) for the complete Mac and Terminal keybinding reference.
- **Kernel pill & Kernel menu:**
  - The TitleBar right cluster always displays a **kernel pill** with a live status dot (`green` ready, `accent` running, `warning` paused, `red` disconnected) and concise interpreter label.
  - Click the kernel pill for `Run All`, `Run Above`, `Run Below`, `Restart Kernel`, `Clear Outputs`, `Switch Interpreter…`, and `Session Details…`.
  - The macOS **Kernel** menu bar also provides `Run All Cells`, `Restart Kernel`, and `Clear All Outputs`.
- **Outputs, `stderr`, and ANSI tracebacks:**
  - `stdout` and `stderr` stream live while a cell executes (scrolling up pauses auto-follow; scrolling back to the bottom resumes it).
  - `stderr` renders in its own danger-accented section (`stderr` label, red accent rail and subtle tint) with ANSI SGR color parsing.
  - Python exceptions render in red-accented error cards with ANSI SGR rendering or structured Python traceback syntax highlighting (stack frame paths, caret markers, and exception summaries).
  - Matplotlib figures render inline as PNGs; Pandas and Polars DataFrames render interactive structured previews (up to 100 rows × 32 columns).
  - Results from older code (`Source edited`) or a previous session (`Saved output`) are labeled clearly; open result technical details to copy the cell revision, actor, and run ID.
- **Saving & Open Recent:**
  - `⌘S` saves the shared notebook in place and publishes the current draft (`overwrite: false`).
  - `⌘⇧S` (**Save As…**) prompts macOS `NSSavePanel` and passes `overwrite: true` once you confirm replacing an existing destination.
  - **File → Open Recent** reorders whenever you open, save, focus an already-open window, or select a notebook in Project Navigator.

### Settings (`⌘,`)

- **Appearance:**
  - **Window translucency:** **Entire window** (default, macOS blurred background across notebook, sidebar, and toolbar; defaults to 85% opacity in dark mode and 90% in light mode, adjustable `0–100%`) or **Sidebar & toolbar only** (opaque notebook surface). macOS **Reduce Transparency** automatically makes all surfaces opaque while preserving your selection.
  - **Theme:** **System**, **Light**, or **Dark**, applied live and persisted. Dark mode uses distinct canvas (`#1c1c1e`) and chrome (`#141416`) tonal separation with subtle active-cell framing.
- **Editor:**
  - **Cell editing:** **Vim** or **Standard**.
  - **Code font size:** Adjustable from **11 px to 24 px** (default **13 px**) with `−`, `+`, and `Default`, applied live and persisted.
- **Local Agent:**
  - Configure any Agent Client Protocol (ACP) executable and optional per-row launch arguments under **Show advanced options**, then click **Save agent settings**.

---

## Using an Agent in the Mac App

- **Inline cell request (`⌘K`):** Inspect the selected text and cell revision, describe the edit, and press `⌘Return` to send (`Return` inserts a newline). **Apply edits and ask** publishes local draft edits first and sends that revision. Open **View reply** beside the cell to read or continue the thread.
- **Project Navigator (`⌘⇧J`):** Lists project notebooks and searchable agent threads (switches to a temporary picker below 1,100 pt width). Use **File → Open Project Folder…** to pin a project root; otherwise Turbobook uses the nearest Git worktree or the notebook's parent folder.
- **Activity & Threads (`⌘⌥B`):** Right panel showing live runs/edits from other editors or agents (**Activity**) and project-wide agent conversations (**Threads**). Below 900 pt width, the panel opens as an overlay; `Esc` closes an unpinned overlay.
- **Scratch runs & provenance:** Scratch evaluations (`Scratch run`) can be promoted into real notebook cells via **Keep as Cell** without re-executing. Clicking any edit or run link in a thread jumps straight to the diff or run receipt; **Needs attention** surfaces queue pauses, edit conflicts, recovered drafts, and pending agent permissions even when both side panels are closed.
- **Durable thread history & reply recovery:** Thread transcripts are saved in private local files (`0700` state directory). If writing a completed agent reply to thread history fails, Turbobook writes a private recovery copy so you can reopen the project and restore the reply once history is writable, without resending the prompt or rerunning notebook actions. If both writes fail, the last project window stays open so you can copy the reply or retry saving.

---

## Shared Sessions, Editors & Agents

An editor-started session (`lifetime: "editor"`) exits when its last attached editor closes. A CLI-started session (`turbobook session start analysis.tb`, `lifetime: "headless"`) stays running until `turbobook session stop [--force]`. Opening the same `.tb` path from any surface joins the running session and preserves its lifetime.

### Terminal, CLI & MCP

- **Inline terminal:** Run `turbobook analysis.tb` to share the exact same kernel in your terminal with real-time delta synchronization, Markdown cells, syntax highlighting, and the `/` command palette.
- **Agent CLI and MCP server:** Commands for live sessions return newline-delimited JSON. Start the MCP server with `turbobook mcp --project DIR --scope-file FILE`. It advertises 32 tools on this branch. [CLI and MCP reference](llms.txt)

Watch the terminal and agent CLI share one Python session in the [45-second recording](shared-session.mp4). You can also [run the same steps](../README.md#share-a-session-with-the-cli).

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

To record the demo again, build the CLI and install tmux, jq, FFmpeg, and Pillow for your Python interpreter. The recording script starts a private tmux server and captures its two terminal panes.

```sh
cargo build --release --locked
python scripts/demo.py --binary target/release/turbobook --output docs/shared-session.mp4
ffmpeg -y -ss 27 -i docs/shared-session.mp4 -frames:v 1 docs/shared-session.png
```

To update the standalone terminal screenshot, run `scripts/hero.sh` with tmux and Python available. [Terminal screenshot](hero.svg)

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked
python3 -m pytest runtime/tests tests
cargo test --locked --manifest-path desktop/Cargo.toml
```

To run the live ACP adapter integration test against a signed-in agent, set `TURBOBOOK_TEST_ACP` and `TURBOBOOK_TEST_HELPER`:

```sh
cargo test --locked --manifest-path desktop/Cargo.toml agent_runtime::real::real_adapter -- --ignored
```

For Mac desktop reply-recovery verification:

- [Headless reply recovery checks](../scripts/desktop/README.md#on-a-mac-that-is-in-use) (safe on a Mac in use)
- [Signed-package desktop checks](../scripts/desktop/README.md#on-a-dedicated-mac-test-desktop) (dedicated test desktop)

The inline terminal interaction is inspired by [fx](https://github.com/vercel-labs/fx). Turbobook is MIT licensed.
