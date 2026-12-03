# Native notebook and shared Python session

Turbobook is a local Python notebook for the terminal and macOS. The terminal, Mac app, and agent CLI can open the same notebook and use the same Python variables. Completed terminal runs stay in scrollback.

Use the Rust CLI for shared sessions. If both terminal editors are installed, configure VS Code and Zed to use the bundled helper at `Turbobook.app/Contents/Helpers/turbobook`. The Go editor writes notebooks directly and omits native result metadata when it saves. Use a copy to edit a native notebook in Go.

## Install

The CLI and terminal editor build on macOS and Linux. Install Rust with rustup and Python 3.12 or later. The project toolchain file selects Rust 1.99.0.

```sh
cargo install --locked --path .
turbobook analysis.tb
```

Build the native Mac app on Apple Silicon with Xcode installed.

```sh
./scripts/bundle-mac.sh
open desktop/target/bundle/Turbobook.app
```

You can also open a saved .tb file from Finder. Opening the same file again selects its existing window. The bundle contains the session executable in `Contents/Helpers/turbobook`. It includes the Python worker source. It uses your Python interpreter and its packages. A terminal session uses the active virtual environment, a notebook-local `.venv`, or Python on `PATH`. From the Mac app you can choose an interpreter. The session status shows which interpreter is in use.

## Edit and run

- Start with an empty cell by running `turbobook`. Pass a `.tb` path to open an existing notebook or start a named one. Opening a notebook displays saved results without running its code.
- Press `Enter` to add a line and `Ctrl+Enter` or `Ctrl+J` to run. Press `Esc` for Vim normal mode, then `Ctrl+D` for cell navigation. Use `j` and `k` to select a cell, `Enter` to edit, `a` and `b` to insert, and `dd` to delete.
- Use `:w [path]` to save, `:wq` to save and quit, `:q` to quit, and `:q!` to discard and quit. Use `:e path` to open another notebook, `:new` to start one, and `:recent` for recent files. `:help` shows commands for runs and recovery.
- In the Mac app, click source to enter insert mode at the pointer. Keyboard entry starts in Vim normal mode by default. Choose **Settings → Editor → Standard** for direct typing. **⌘Return** and **⇧Return** run the focused cell in either mode. Edits become shared when you run, leave the cell, or save. If another client edits that cell first, the editor combines independent line changes and lets you resolve overlapping changes.
- In Terminal, `:queue` and `:history` show run numbers. Use `:cancel #2` to cancel waiting run 2 or `:keep #2` to keep a scratch result. Numbers apply within the current session. The terminal shows both versions of changed code before you choose how to proceed.
- If a Python run fails or is interrupted, the queue pauses. For a queued cell that changes before execution, choose the submitted source, the current revision, or cancel the run.

The Mac app opens each notebook in its own window with both side panels closed. Click a cell to edit or use its gutter control to run or stop Python. A successful result from the current revision appears directly below the source. A result from older code or an earlier Python session has a label. Open the result’s technical details to copy the producing revision, actor and available run ID. **View → Python technical details…** shows the interpreter and any runs with an unknown outcome.

Use **File → Open Recent** to return to a notebook or the **Window** menu to switch between open windows. When first used, the native editor imports recent files from the Go editor. Each editor then keeps its own list. **⌘S** saves the shared notebook and publishes the current draft. A failed save leaves the notebook open for correction.

An editor-started session ends when its last editor closes. A session started with `turbobook session start` is headless and lasts until explicitly stopped. Opening the same path joins the running session and keeps its original lifetime.

## Use an agent in the Mac app

Choose **Turbobook → Settings… → Local Agent** and choose the executable for your Agent Client Protocol (ACP) adapter. Under **Show advanced options**, add one row per argument, then choose **Save Agent**. The adapter uses its own account and authentication.

In **Settings → Appearance**, **Entire window** applies the macOS blurred background to the notebook, agent conversation, sidebar, and toolbar. New installations use 85% background opacity in dark mode and 90% in light mode. Set **Background opacity** to **0%** to remove the workspace tint. Drag the slider to preview a change, or press Tab to focus it and use an arrow key to adjust it by one percentage point. Text stays opaque. Floating panels keep a background so you can read them over a cell. Choose **Sidebar & toolbar only** to keep the notebook opaque. The macOS **Reduce Transparency** setting makes all surfaces opaque and preserves your selection.

- Press **⌘K** in a cell. Check the selected text and revision, then describe the change. **⌘Return** sends and Return inserts a line break. **Apply edits and ask** shares the edited code with the open notebook and sends that version to the agent. Use **⌘S** to write the notebook to disk. After the request starts, focus returns to the cell. Open **View reply** beside that cell to read or continue its conversation.
- Use **⌘⇧J** for project navigation. At widths below 1,100 points it opens a temporary picker. Below 900 points the right panel opens over the notebook. Choose either side independently. Each window keeps its selected conversation, draft, and reading position.
- Choose **New thread** for project-wide work. Attach a cell or notebook to see its captured revision before Send. A change notice identifies an older attachment. Agent tools read the live notebook. Follow a turn’s edit or run link in the right panel to inspect what happened. **Back to thread** returns to the conversation. **Needs attention** provides access to pending decisions while the sides are closed.
- Choose **File → Open Project Folder…** to group notebooks under a directory. Otherwise the app uses the nearest Git worktree or the notebook’s parent folder. Thread history is stored in private local files. Opening a thread reads its transcript. When a cell request finishes, an adapter that supports resuming can exit. Each project retains up to four idle adapters for follow-up requests. The saved thread stays available after the adapter exits. If the agent cannot continue, review the resend action before sending the message again. Search thread titles in the navigator. Use the thread actions menu to rename or delete a thread.
- Choose **Activity** to inspect work from another editor or agent. Open a change to review the applied code and copy its exact revisions. Run details show the actor ID, run ID and source revision. **Cancel request** stops the agent turn. To interrupt Python that is already running, use the stop control on its cell.

If Turbobook cannot write a completed agent reply to thread history, it saves a private recovery copy. You can close the project after the app confirms that copy was saved. Reopen the same project and select the original thread to read the reply, even if history is still read-only. Once history is writable, opening the project or sending a follow-up restores the original turn. Recovery does not send the prompt or run its notebook actions again. If both writes fail, the last project window stays open so you can retry the save or copy the reply.

## Use the same notebook in other editors

Start the notebook in the Mac app or with `turbobook session start analysis.tb`. In VS Code, open **Turbobook: Open Live Notebook**, select the file, and run an existing cell. In Zed, run **Turbobook: Run Existing Cell** with the notebook path and a cell number or stable ID. The task prints Python output in execution order. Its `--json` option returns the structured result. Both clients submit the reviewed cell revision to the same Python interpreter. The session process owns all writes to the physical notebook.

- [Install the VS Code notebook adapter](../integrations/vscode/README.md)
- [Configure the stock Zed task](../integrations/zed/README.md)

## Drive a notebook from an agent

```sh
turbobook session start analysis.tb
printf 'x = 41\n' | turbobook --notebook analysis.tb cell add --stdin --run --request-id setup
printf 'x + 1\n' | turbobook --notebook analysis.tb eval --stdin --request-id check
turbobook --notebook analysis.tb cell list
```

Commands return one JSON object with `version`, `type`, and usually `data`. `watch` returns one event per line. Use `--notebook PATH` or `--session ID` to select a session. If exactly one session is open, the CLI can select it for you. Set `--actor NAME` to identify the caller in run history.

| Command | Use |
| --- | --- |
| `session list`, `session status`, `session stop` | Find a session, read its interpreter and state, or end it. Use `--force` to discard unsaved shared work and stop active or queued runs. |
| `cell list`, `cell get ID`, `cell add --stdin`, `cell edit ID --revision N --stdin`, `cell delete ID --revision N` | Inspect and modify cells. Add or edit with `--run --request-id KEY` to publish and submit in one request. |
| `cell run ID --revision N --request-id KEY`, `eval --stdin --request-id KEY` | Run a cell or scratch code. Use `--detach` to receive a run ID immediately. The default waits for a result or a queue pause. |
| `run get ID`, `run wait ID`, `run list`, `run keep ID` | Inspect runs, wait for a result, or copy completed scratch source and output into a notebook cell. Keeping a scratch run does not execute it again. |
| `queue`, `queue resume PAUSE`, `run resolve PAUSE submitted\|current\|cancel`, `run interrupt ID`, `run cancel ID` | Inspect the queue and control execution. Supply `--revision N` when choosing the current source. Resume a failed or interrupted queue using its pause ID. |
| `run export ID FILE --output N`, `run table ID --output N` | Export a PNG or read a structured preview. Use the same subcommands under `cell` with a cell ID for saved output. Output indexes start at zero. |
| `watch --after N`, `save --revision N`, `recover restore\|discard` | Follow session events, save the shared revision you reviewed, or choose whether to restore crash recovery data. A save reports cells with private drafts. |
| `verify PATH` | Run the saved file from the top in a fresh Python interpreter. This can repeat side effects from its code. Its report identifies the exact saved file by SHA-256 digest. |

Use the cell revision from `cell get ID` when editing or running that cell. Use the notebook revision from `session status` when saving. When selecting the current source for a paused run, use the `current_revision` from `queue`.

For notebooks with large results, use `session status --metadata` to read sources and output references. Use `cell get ID --metadata` to read the cell revision. Use `cell run ID --revision N --request-id KEY --metadata` to wait for a run without transferring its output. Use `run preview ID` to read a bounded preview.

A repeated request ID with identical input returns the original run for that session. A disconnected CLI does not cancel its run. Exit codes are `0` for success or acceptance, `1` for a finished Python failure or cancellation, `2` for a rejected request, `3` for a paused wait, and `4` for a client or connection failure or an unknown execution outcome.

### Connect a notebook tool client

Open a notebook in Turbobook, or run `turbobook session start analysis.tb`. Start the tool server with `turbobook mcp --project /absolute/project --scope-file /absolute/private/scope.json`. The server reads requests on standard input and writes responses on standard output. This interface uses the Model Context Protocol (MCP).

The Mac app manages the scope file. For another client, create an owner-only file (mode `0600`) with an actor name, for example `{"actor":"my-agent"}`. Set a different actor name for each independent turn. Each tool call requires an explicit `notebook` path inside the project. The session checks that it still owns the requested path when it accepts the call.

| Tool | Action |
| --- | --- |
| `read_notebook` | Read current cell IDs, source revisions and output references. Supply `cell` to read one cell. |
| `add_cell`, `edit_cell`, `delete_cell` | Append a cell, replace its source, or remove it. To edit or delete a cell, supply its stable ID and reviewed revision. |
| `run_cell`, `run_scratch` | Queue a reviewed cell or scratch source in the notebook's Python interpreter. The reply contains the run ID. |
| `get_run`, `get_edit` | Read run status and output previews, or read both source versions and the actor for a specific edit. |

Supply a `request_id` for each change or execution. Retry with the same actor, ID, notebook and input to retrieve the accepted result. Reusing an ID with different input for the same edit request or run returns a conflict. The session keeps execution results until it ends.

For inline work, include `notebook`, `session`, `cell` and `revision` in the private scope. Get the `session` ID from `turbobook --notebook PATH session status`. The agent can replace the selected source at that revision. It can run that revision or the replacement accepted from the same actor. The notebook session rejects the scope after a restart. The server reads the scope for each call. Removing the scope file disables further calls. For Mac app turns, the server also checks that the app still holds the turn's file lock. This lock is a lease.

Each accepted source change has an ID, an actor, and its previous and resulting cell revisions. Clients can request the two source versions by edit ID. Saving keeps this history in private local state, associated with the path and digest of the saved notebook. Crash recovery includes unsaved edits. The shared version 1 notebook file contains its current cells and output.

## Output and recovery

The Python worker shows stdout, stderr, tracebacks, and the last expression. Use `display(value)` to show another value. For plots, pass a Matplotlib figure to `display()` or return it as the last expression. Pandas and Polars data frames can produce a structured preview with at most 100 rows and 32 columns. The preview reports omissions caused by row, column, value, and byte limits. The Mac app shows previews and PNGs under their cells. The terminal shows text, and the CLI can retrieve the same saved preview or image.

In the Mac app, a running cell follows the latest lines of standard output or standard error. Scroll up inside the output to read earlier lines. Scroll back to the bottom to follow new lines again. The cell and the Activity panel keep separate scroll positions.

Files use `.tb` version 1 JSON with stable cell IDs. A save writes the shared revision, including cell output, through an atomic file replacement. Scratch history lasts for the session unless you keep a run as a cell. Crash recovery stores unsaved notebook work locally. Restoring it starts with fresh Python variables and an empty queue. A run that lost its process has an unknown outcome. Decide whether to rerun it before repeating any writes it might have made.

## Session updates and durable edits

The Mac app subscribes over the local Unix socket. The first response gives the notebook state and its position in the event stream. Later responses describe the affected cells and runs. Reconnecting at a known position replays missed changes. A gap reloads the current state. This is snapshot and delta synchronization.

When the session accepts a Mac cell edit or run, it returns the event position for that operation. The Mac waits for its view to reach that position before it clears the draft or moves to another cell. If the cell is gone when the view reaches that position, the Mac preserves the draft.

Notebook state contains references to output. The Mac app requests output when it needs to display it. Image and table data travel in bounded chunks. Rendering several changes together preserves their execution order. The terminal and agent CLI keep their existing JSON version.

Recovery uses an atomic base record and an append-only local log of changed drafts, cells, and runs. A draft acknowledgement follows a disk sync. The log records a run before Python receives it, and records its result when it finishes. Periodic compaction replaces the log with the current recovery state. This is a write-ahead log. Older recovery files remain readable. After a restore, select **Recovered Drafts** in any attached Mac window to open one remaining draft. The other drafts stay available.

## Development

```sh
cargo test --locked
cargo build --locked
python -m pytest runtime/tests tests
cargo test --locked --manifest-path desktop/Cargo.toml
```

To check a signed-in agent, set `TURBOBOOK_TEST_ACP` to its executable and `TURBOBOOK_TEST_HELPER` to the bundled helper. The following test starts a disposable notebook, edits and runs one cell, and checks that a restored thread can recall its earlier message.

```sh
cargo test --locked --manifest-path desktop/Cargo.toml agent_runtime::real::real_adapter -- --ignored
```

The terminal test uses tmux. The Python tests for rich outputs use pytest with pandas, Polars, and Matplotlib installed. Run the bundle script to test the packaged desktop app.

Run the [headless reply recovery checks](../scripts/desktop/README.md#on-a-mac-that-is-in-use) on a Mac in use. The [signed-package checks](../scripts/desktop/README.md#on-a-dedicated-mac-test-desktop) use native windows, keyboard input and screenshots. Run these on a dedicated test desktop.

The inline terminal follows the interaction used by [fx](https://github.com/vercel-labs/fx). Turbobook is MIT licensed.
