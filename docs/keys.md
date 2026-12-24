# Keys and Commands

Complete keyboard shortcut and command reference for the **Rust inline terminal** and the **native GPUI Mac app**.

---

## Terminal (`turbobook`)

The inline terminal starts in **Insert** mode on a growing `┃ ` prompt at the bottom of your terminal. Completed cells and outputs stream directly into normal terminal scrollback.

### Inline editor (inside a cell)

| Key | Action |
| --- | --- |
| `Ctrl+Enter` or `Ctrl+J` | Run current code cell (or render Markdown cell) from any mode and open a fresh prompt |
| `Enter` (Normal mode, Markdown) | Render Markdown cell |
| `Esc` | Switch from Insert/Visual mode to Vim Normal mode |
| `Ctrl+D` (Normal mode) | Publish edits and enter **Cell navigation** mode |
| `/` (Insert mode, empty prompt) | Open the `/` slash command palette |
| `Ctrl+P` (any mode) | Open the `/` slash command palette |
| `:` (Normal mode) | Open the `:` command line |
| `Up` / `Down` (first/last line, clean prompt) | Recall previous / next cell into the prompt |
| `Ctrl+C` | Interrupt active Python run; when idle, quit if clean (or prompt `:w` / `:q!`) |

Inside a cell, Vim editing is powered by `modalkit` default Vim bindings: Normal, Insert, and Visual (`v` / `V`) modes, counted operators and motions (`d2w`, `c$`, `y}`, `gg`, `G`, `f`/`F`/`t`/`T`), text objects (`iw`, `i"`, `i(`, etc.), search (`/` / `?`, `n` / `N`), undo/redo (`u` / `Ctrl+R`), `.` repeat, macros (`q` / `@`), and bracketed paste.

### Cell navigation (`Esc` then `Ctrl+D`)

| Key | Action |
| --- | --- |
| `j` / `k` or `Down` / `Up` | Select next / previous cell |
| `g` / `G` | Jump to first / last cell |
| `Enter` | Edit selected cell (opens in Vim Normal mode; Insert mode if notebook is empty) |
| `i` or `Esc` | Return to a new-cell prompt in Insert mode |
| `Ctrl+Enter` or `Ctrl+J` | Run selected code cell (or render selected Markdown cell) |
| `a` / `b` | Insert a new cell below / above the selected cell (Insert mode) |
| `J` / `K` | Move selected cell down / up |
| `c` | Duplicate selected cell below |
| `m` / `y` | Convert selected cell to Markdown / Python code |
| `x` | Clear outputs of the selected cell |
| `dd` | Delete the selected cell (press `d` twice) |
| `/` or `Ctrl+P` | Open the `/` slash command palette |
| `:` | Open the `:` command line |

### Slash command palette (`/` or `Ctrl+P`)

Type to filter by name, alias, or description. Use `Up`/`Down` (or `Ctrl+P`/`Ctrl+N`, `Ctrl+K`/`Ctrl+J`) to select, `Tab` or `Enter` to run, and `Esc` or `Ctrl+C` (or `Backspace` on an empty query) to close.

| Command | Aliases | Shortcut | Action |
| --- | --- | --- | --- |
| `/run` | — | `Ctrl+Enter` | Run current cell (or render Markdown) |
| `/all` | `/run-all` | — | Run all code cells |
| `/above` | `/run-above` | — | Run code cells above current |
| `/below` | `/run-below` | — | Run current cell and cells below |
| `/restart [python]` | `/restart-kernel` | — | Restart Python kernel (optionally switch interpreter) |
| `/clear` | `/clear-all`, `/clear-outputs` | — | Clear all cell outputs |
| `/clear-cell` | — | `x` | Clear current cell output |
| `/md` | `/markdown` | `m` | Switch cell to Markdown |
| `/code` | `/python` | `y` | Switch cell to Python code |
| `/new` | `/below-new`, `/add` | `a` | Insert new cell below |
| `/above-new` | `/insert-above` | `b` | Insert new cell above |
| `/dup` | `/duplicate` | `c` | Duplicate current cell |
| `/move up\|down\|N` | `/move-up`, `/move-down` | `J`/`K` | Move current cell up, down, or to 1-based `#N` |
| `/delete` | `/del`, `/rm` | `dd` | Delete current cell |
| `/save [path]` | `/w` | `:w` | Save notebook |
| `/save! [path]` | `/w!` | `:w!` | Save notebook (overwrite existing destination) |
| `/export [path.ipynb] [--force]` | `/ipynb` | — | Export notebook to `.ipynb` |
| `/recent` | — | `:recent` | Open a recent notebook (`j`/`k` or arrows, `Enter`, `Esc`) |
| `/history` | — | `:history` | Print session run history |
| `/queue` | — | `:queue` | Show active and queued runs |
| `/resume` | — | `:resume` | Resume paused execution queue |
| `/help` | `/?` | `:help` | Show shortcuts and commands |
| `/quit [!]` | `/q`, `/exit` | `:q` | Quit Turbobook (pass `!` to force quit) |

### Colon commands (`:`)

Press `:` in Cell navigation or Vim Normal mode, type the command, and press `Enter` (`Esc` or `Ctrl+C` cancels).

| Command | Action |
| --- | --- |
| `:w [path]` | Save notebook (refuses to overwrite a different existing path) |
| `:w! [path]` | Save notebook, overwriting an existing destination |
| `:wq [path]` / `:wq! [path]` | Save and quit |
| `:q` / `:q!` | Quit (refuses if unsaved) / force quit without saving |
| `:e path.tb` | Open another notebook |
| `:new [path.tb]` | Start a new notebook |
| `:recent` | Pick from recent notebooks (`j`/`k` or arrows, `Enter`, `Esc`) |
| `:md` / `:markdown` / `:code` | Switch current cell between Markdown and Python code |
| `:restart [python]` | Restart Python kernel (optionally with another interpreter) |
| `:clear` | Clear outputs on all cells |
| `:export [path.ipynb]` / `:export! [path.ipynb]` | Export to `.ipynb` (`!` overwrites existing file) |
| `:queue` / `:history` | Show active/queued runs or full session run history (`#N` indices) |
| `:resume` | Resume queue paused after a failure or worker disconnect |
| `:resolve current\|cancel` | Run the reviewed current revision or cancel the queued run |
| `:cancel #N` | Cancel queued run `#N` |
| `:keep` / `:keep #N` | Copy current edits to a new cell, or copy experiment `#N` to an unexecuted cell |
| `:draft` / `:discard` | Open a recovered draft / discard local edits on the current cell |
| `:ours` / `:theirs` | Resolve an edit conflict in favor of your edits or latest shared code |
| `:help` | Print inline shortcut and command help |

When opening a notebook with crash-recovery data, the recovery prompt accepts `y` (restore), `n` (discard), or `Esc` (close).

---

## Native Mac App (`Turbobook.app`)

### Window, app, and panels

| Shortcut | Action |
| --- | --- |
| `⌘N` | New Window opens an untitled notebook in a separate window. |
| `⌘T` | New Tab opens an untitled notebook in the current project. |
| `⌘F` | Find text in the notebook. Press Return or Shift-Return to move between matches. Press Esc to edit the current match. If no match remains, Esc returns to the original cell. |
| `⌘O` | Open Notebook… |
| `⌘S` | Save. For an untitled local notebook the dialog starts in the current project, or in your home directory if there is no project. |
| `⌘⇧S` | Save As… (overwrites destination after macOS save-panel confirmation) |
| `⌘W` | Close Notebook |
| `⌘,` | Open **Settings…** (**Appearance**: translucency, opacity, Theme `System`/`Light`/`Dark`; **Editor**: `Vim`/`Standard` mode and Code font size `11–24 px`; **Connections** for fx, custom ACP agents and SSH) |
| `⌘⇧P` | Open the command palette. Type “checkpoint” or “branch” for [notebook branches](notebook-branches.md). |
| `↑` / `↓`, `Space`, `⌘↩` in a branch comparison | Move between rows. Toggle selection. Preview the selected source. Press `⌘↩` again to insert it without running it. |
| `⌘K` | Open or dismiss the temporary agent prompt over the notebook. Press `⌘↩` to send or `Esc` to discard. |
| `⌘B` or `⌘⇧J` | Toggle Project Navigator |
| `⌘⌥B` | Toggle the pane for Agent, Activity, Vars and Data. Choose its side in **Settings → Appearance → Agent pane**. |
| `⌘Q` | Quit Turbobook |

Kernel-wide actions are available in the TitleBar **kernel pill** (`Run All`, `Run Above`, `Run Below`, `Restart Kernel`, `Clear Outputs`, `Switch Interpreter…`, `Session Details…`) and in the **Kernel** menu bar (`Run All Cells`, `Restart Kernel`, `Clear All Outputs`).

### Edit a cell

Scroll over source or output to move the notebook. Click inside a long table or log to scroll its rows. At either end, the next scroll moves the notebook. Move the pointer to the gutter to scroll the notebook directly.

Press `Tab` to focus a result table. Use `←` or `→` to select a column. Press `S` to sort in descending order. Press it again for ascending order and a third time for the original order. You can also focus **Sort** and press Return or Space. The filter and CSV actions use the current order.

Click source to type at the pointer. In Vim, the block cursor indicates Normal mode. The thin bar indicates Insert mode. An underline marks the moving end of a Visual selection. Press `Esc` to go from Insert or Visual to Normal. Press `Esc` again to select the cell. In Standard mode, press `Esc` once. A prompt or viewer closes first.

### Select cells

Click the gutter or press `Ctrl+D` in Normal or Standard mode. The status bar shows **CELL**. The following commands act on cells only while the notebook has focus.

| Keys | Action |
| --- | --- |
| `j` / `k` or `↓` / `↑` | Select the next or previous cell. |
| `g` / `G` or `Home` / `End` | Select the first or last saved cell. |
| `⇧↓` / `⇧↑` | Extend or reduce the selection. Press `Esc` to return to one cell. |
| `Return` / `i` | Return to the last cursor position or start typing immediately. |
| `a` / `b` | Add a cell below or above and start typing. |
| `J` / `K` or `⌥↓` / `⌥↑` | Move the selection down or up. |
| `yy` · `p` / `P` | Copy cells. Paste source below or above. Copies have no outputs. |
| `dd` / `u` | Delete selected cells or undo the last structural change. Undo cannot reverse a run's external effects. |
| `⌘⇧D` | Duplicate below. |
| `⌘⇧−` / `⌘⇧M` | Split at the cursor or merge with the next cell. |
| `m` / `c` / `s` | Change the cell type to Markdown, Python or SQL. |
| `za` / `zc` / `zo` | Toggle, fold or expand source. |
| `o` / `Space` | Toggle inline output or open the output viewer. |
| `?` | Show keyboard shortcuts in Cell mode. While editing, click **Help** in the status bar. |

Use `⌘Z` and `⌘⇧Z` for text undo and redo in the editor. A cell operation checks the selected revisions. If another editor changes the selection, select the cells again. Structural history keeps up to 50 changes. It retains at least the latest change when source and output text exceed the 256 MiB history budget.

### Run and inspect results

The **Run** button in the status bar and `⌘Return` use the same selection. The number in the button is the selection size. The app runs code cells in notebook order and skips Markdown in a range. The triangle beside one cell runs only that cell.

When connected, click the gutter to submit the current edit and enter Cell mode. If a selected cell still has an unsaved edit, the app stops the run and gives the cell number. Save the edit before you run the selection again.

| Keys | After the server accepts the run |
| --- | --- |
| `⌘Return` or `Ctrl+Return` | Stay at the cursor. Show results inline unless the output is folded. |
| `⇧Return` | Select the cell after the selection, or the empty input at the end. |
| `⌥Return` | Insert a cell below the selection and start typing. |
| `⌘⌥Return` | Inspect the last requested run from the editor or cell selection. |
| `Ctrl+C` | Interrupt the active run. |

Run keys also work inside the editor. Markdown renders a preview. Selected executable cells run in notebook order. For a new result, `⇧Return` and `⌥Return` show a summary in the header. To read a log, press `⌘⌥Return`. Scroll up to pause following. Press `End` to return to the latest lines. Press `Esc` to restore the prior focus. If a run fails and the queue pauses, review the error before you select **Resume**.

For example, run a training cell with `⇧Return`. Wait for the next cell to be selected. Press `i` and type. Use `⌘⌥Return` to inspect the log and `Esc` to continue typing. Use `⌘K` for an agent prompt. The prompt receives its own run keys.

Use the matching desktop and session server for range operations and structural undo. A session that was already running during an app update can still use the earlier server. Save work and retain any required Python values before stopping that session.
