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
| `:resolve submitted\|current\|cancel` | Resolve a queued run whose source changed before execution |
| `:cancel #N` | Cancel queued run `#N` |
| `:keep` / `:keep #N` | Copy current edits to a new cell, or promote scratch run `#N` to a cell |
| `:draft` / `:discard` | Open a recovered draft / discard local edits on the current cell |
| `:ours` / `:theirs` | Resolve an edit conflict in favor of your edits or latest shared code |
| `:help` | Print inline shortcut and command help |

When opening a notebook with crash-recovery data, the recovery prompt accepts `y` (restore), `n` (discard), or `Esc` (close).

---

## Native Mac App (`Turbobook.app`)

### Window, app, and panels

| Shortcut | Action |
| --- | --- |
| `⌘N` | New Notebook |
| `⌘O` | Open Notebook… |
| `⌘S` | Save |
| `⌘⇧S` | Save As… (overwrites destination after macOS save-panel confirmation) |
| `⌘W` | Close Notebook |
| `⌘,` | Open **Settings…** (**Appearance**: translucency, opacity, Theme `System`/`Light`/`Dark`; **Editor**: `Vim`/`Standard` mode and Code font size `11–24 px`; **Local Agent**: ACP adapter) |
| `⌘K` | Ask local agent inline on the active cell |
| `⌘⇧J` | Toggle Project Navigator |
| `⌘⌥B` | Toggle Activity & Threads right panel |
| `⌘Q` | Quit Turbobook |

Kernel-wide actions are available in the TitleBar **kernel pill** (`Run All`, `Run Above`, `Run Below`, `Restart Kernel`, `Clear Outputs`, `Switch Interpreter…`, `Session Details…`) and in the **Kernel** menu bar (`Run All Cells`, `Restart Kernel`, `Clear All Outputs`).

### Inside a cell

| Shortcut | Action |
| --- | --- |
| `⌘Return`, `⇧Return`, or `Ctrl+Return` | Run code cell; on a Markdown cell, render preview (`⇧Return` also advances to the next cell) |
| `⌘⇧D` | Duplicate active cell below |
| `Ctrl+C` | Interrupt active Python run |
| `Ctrl+D` | Publish edits and enter **Cell navigation** mode (in Standard mode or Vim Normal mode; renders Markdown preview) |
| `Esc` | In Vim mode, enter Normal mode; on a Markdown cell in Normal/Standard mode, render preview |
| `⌘Z` / `⌘⇧Z` | Undo / Redo (preserved across cell switches, mode changes, and syncs) |

### Cell navigation (between cells)

Press `Ctrl+D` (from Normal or Standard mode) or click a cell's gutter to enter cell navigation mode.

| Shortcut | Action |
| --- | --- |
| `j` / `k` (Vim mode) or `Down` / `Up` | Select next / previous cell |
| `Enter` | Edit selected cell |
| `⌘Return`, `⇧Return`, or `Ctrl+Return` | Run selected code cell |
| `a` / `b` | Insert new cell below / above |
| `dd` | Delete selected cell (press `d` twice) |
| `Shift+K` / `Shift+J` or `Option+Up` / `Option+Down` | Move selected cell up / down |
| `⌘⇧D` | Duplicate selected cell below |
| `m` / `y` | Convert selected cell to Markdown / Python code |

Each cell also exposes a quick **`MD` / `Py`** toggle button and a **`…`** cell actions menu (`Insert Cell Above`, `Insert Cell Below`, `Move Cell Up`, `Move Cell Down`, `Duplicate Cell`, `Convert to Markdown`/`Convert to Code`, `Run Above`, `Run Below`, `Clear Output`, `Ask Agent…`, `Delete Cell`).
