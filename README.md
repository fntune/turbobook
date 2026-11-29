# turbobook

> A vim-native notebook for Python that lives in your terminal.

```bash
turbobook analysis.tb
```

turbobook puts notebook cells, a live Python kernel and real vim editing in one terminal window. No browser tab, no Electron app, no mouse. Open a file, move between cells with `j` and `k`, edit with the motions your fingers already know, and run a cell with `Ctrl+Enter`.

---

## Why turbobook

Notebooks are the fastest way to explore data, but the tools around them pull you out of the editor. Browser notebooks want the mouse, and most of their vim modes map a few keys without letting operators and motions combine. turbobook starts from the other end: an editor first, with a kernel attached.

- **Vim that composes.** Operators take counts and motions, so `d2w`, `c$`, `y}` and `dt)` do what you expect, with vim's inclusive, exclusive and linewise rules.
- **A kernel that remembers.** One Python process stays up for the whole session, so variables, imports and loaded data carry over from cell to cell.
- **Run from anywhere.** `Ctrl+Enter` runs the focused cell whether you are navigating, typing or selecting.
- **Files that diff.** Notebooks are `.tb` files: indented JSON with a stable random ID per cell, so reordering or rerunning cells keeps `git diff` readable.
- **Small and local.** A single Go binary plus a standard-library Python runtime. Nothing to sign in to, and nothing left running after you quit.

---

## Install

You need:

- **Go 1.24 or newer** to build.
- **Python 3.12 or newer**, available as `python` on your `PATH`. An activated virtual environment works, and its packages are what your cells can import.
- **macOS or Linux.** The kernel talks over a Unix socket, so Windows is not supported.

```bash
git clone https://github.com/fntune/turbobook
cd turbobook
go build -o turbobook .
```

Keep the binary next to the `runtime/` folder in the clone, because that is where turbobook looks for its Python runtime. To run it from anywhere, add the clone to your `PATH`:

```bash
export PATH="$PWD:$PATH"   # add this to your shell profile to keep it
```

---

## Quick start

```bash
turbobook               # splash screen with your recent notebooks
turbobook analysis.tb   # open an existing notebook
```

1. Press `a` to add a cell below the focused one. You land in insert mode.
2. Type `x = 41` and press `Ctrl+Enter` to run it.
3. Press `Esc` for vim normal mode, then `Ctrl+D` to leave the cell.
4. Press `a` again, type `x + 1` and run it. The kernel still knows `x`, so you get `42`.
5. Type `:w analysis.tb` to save, then `:q` to quit.

---

## Keys

### Between cells

| Key | Action |
|-----|--------|
| `j` / `k` (or arrows) | Move focus down / up |
| `Enter` | Edit the focused cell (opens in vim normal mode) |
| `Ctrl+Enter` | Run the focused cell |
| `a` / `b` | Add a cell below / above and start typing |
| `dd` | Delete the focused cell |
| `:` | Command line |

### Inside a cell

Normal mode works like vim. `Esc` returns to normal mode, and `Ctrl+D` leaves the cell.

| Group | Keys |
|-------|------|
| Motions | `h` `j` `k` `l` `w` `b` `e` `W` `B` `E` `0` `^` `$` `gg` `G` `{` `}` |
| Operators | `d` `c` `y` with a count and any motion, plus `dd` `cc` `yy` `D` `C` `Y` |
| Find and till | `f` `F` `t` `T` and a character, then `;` / `,` to repeat |
| Insert | `i` `a` `I` `A` `o` `O` |
| Visual | `v` for characters, `V` for lines, then an operator |
| Edit | `x` `r` `~` `J` `p` `P` |
| Search | `/` forward, `?` backward, `n` / `N` to step through matches |

Some terminals can't send `Ctrl+Enter` as its own key. `Ctrl+J` does the same thing.

### Commands

| Command | Action |
|---------|--------|
| `:w` | Save, including cell outputs |
| `:w path.tb` | Save to a new path |
| `:wq` | Save and quit |
| `:q` | Quit (refuses if there are unsaved changes) |
| `:q!` | Quit without saving |

---

## The `.tb` format

A notebook is plain JSON, written with indentation so changes show up line by line:

```json
{
  "version": 1,
  "metadata": {
    "title": "analysis",
    "modified": "2026-01-01T12:00:00Z"
  },
  "cells": [
    {
      "id": "3f2a1c8b-...",
      "type": "code",
      "source": "import pandas as pd\ndf = pd.read_csv('data.csv')",
      "outputs": [],
      "meta": { "exec_count": 1, "exec_ms": 42 }
    }
  ]
}
```

Each cell keeps its random ID for life, so moving or rerunning a cell changes only the lines that belong to it.

---

## How it works

```
turbobook (Go binary)
├── Bubble Tea UI                 event loop and terminal rendering
├── vim layer (pure functions)    (VimState, Buffer, key) → (VimState, Buffer, Action)
│   ├── normal mode               operators, motions, counts, registers
│   ├── insert mode               text input and control keys
│   └── visual mode               character and line selection
├── kernel client                 Unix socket connection to the Python runtime
└── .tb format                    versioned JSON with stable cell IDs

Python runtime (child process)
└── socket server                 JSON-RPC with Content-Length framing
    ├── execute                   runs code in one shared namespace, captures stdout and stderr
    └── ready / shutdown          start-up and exit handshake
```

The vim layer has no side effects. Every key press is a function from the current state and buffer to a new state, a new buffer and an action, and the UI carries out the action. That keeps the editor easy to test with plain Go unit tests.

---

## Status

Working alpha. Vim editing, cell management, kernel execution and the `.tb` format work today. Text objects such as `iw` and `ip`, and undo, are not in yet. On the roadmap: code completion through a language server, SQL cells, and commands that write or fix a cell with AI.

---

## Development

```bash
go test ./...                # Go unit tests
python -m pytest             # Python runtime tests (needs pytest)
```

---

## License

MIT. See [LICENSE](LICENSE).
