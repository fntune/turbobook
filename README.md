# turbobook

Terminal notebook editor with vim keybindings and a live Python kernel.

```
turbobook notebook.tb
```

---

## What it is

turbobook is a TUI notebook editor built for the terminal. It stores notebooks as JSON (`.tb` files), runs a local Python kernel over a Unix socket, and uses a vim-modal editing model throughout.

It is **not** a Jupyter frontend. It uses a custom lightweight runtime instead of the Jupyter wire protocol, with simpler IPC and faster startup.

## Features

- **Vim keybindings** — normal, insert, and visual modes across all cells
- **Live Python kernel** — execute cells against a persistent Python process; outputs stream back in real time
- **Cell navigation** — `j`/`k` to move between cells, `o`/`O` to insert, `dd` to delete
- **Command mode** — `:w` to save, `:w!` to save with outputs, `:q` to quit
- **Recent files** — splash screen with recent notebooks on launch
- **JSON format** — diff-friendly `.tb` files, no YAML noise

## Installation

Requires Go 1.21+ and Python 3.10+.

```bash
git clone https://github.com/fntune/turbobook
cd turbobook
go build -o turbobook .
```

Optionally put the binary on your `$PATH`:

```bash
sudo mv turbobook /usr/local/bin/
```

## Usage

```bash
# Open an existing notebook
turbobook notebook.tb

# Create a new notebook (opens splash screen)
turbobook
```

### Key bindings

| Mode | Key | Action |
|------|-----|--------|
| Normal | `j` / `k` | Move focus down / up |
| Normal | `Enter` | Enter editor mode |
| Normal | `o` / `O` | Insert cell below / above |
| Normal | `dd` | Delete cell |
| Normal | `Ctrl+Enter` | Execute cell |
| Normal | `:` | Command mode |
| Insert | `Esc` | Return to normal mode |
| Command | `:w` | Save (no outputs) |
| Command | `:w!` | Save with outputs |
| Command | `:q` | Quit |

Standard vim motions (`w`, `b`, `e`, `0`, `$`, `gg`, `G`) and operators (`d`, `c`, `y`) work in editor mode.

## File format

Notebooks are stored as `.tb` JSON files:

```json
{
  "version": "1",
  "cells": [
    {
      "id": "abc123",
      "type": "code",
      "source": "print('hello')",
      "outputs": []
    }
  ]
}
```

Outputs are only written when you save with `:w!`.

## Architecture

```
main.go              Entry point, Bubble Tea program setup
internal/
  ui/                Root model, view composition
  vim/               Vim state machine (normal/insert/visual)
  state/             App state, reducers, key bindings
  kernel/            Python subprocess manager, IPC client
  buffer/            Text buffer for cell editing
  format/            .tb file serialization, recent files
runtime/             Python runtime (launched as subprocess)
```

The kernel runs as a subprocess connected over a Unix domain socket. The Go process is the controller; the Python process evaluates code and streams results back as JSON messages.

## Status

Core editing and execution works. On the roadmap: LSP integration, SQL cells with remote connections, AI-assisted generation and fixes.

## License

MIT
