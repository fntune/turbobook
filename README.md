# turbobook

turbobook is a Python notebook that runs in your terminal, with vim keybindings and a live Python kernel.
It is for you if you work in vim and the terminal and want notebook-style exploration without a browser tab or a mouse.

[![CI](https://github.com/fntune/turbobook/actions/workflows/ci.yml/badge.svg)](https://github.com/fntune/turbobook/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

The [native Mac notebook and Rust terminal](docs/native-notebook.md) share a live Python session with the agent CLI, VS Code, and Zed. Build the Mac app with `./scripts/bundle-mac.sh`. The release and build instructions below apply to the Go terminal editor.

![turbobook with three Python cells run, their output shown under each cell, and the last cell open in vim normal mode](docs/hero.svg)

*turbobook on [`examples/demo.tb`](examples/demo.tb) in a 100x22 terminal: all three cells have run in one kernel, so later cells use variables from earlier ones, and the last cell is open in vim normal mode after `3w`. Captured from a real session with tmux; re-render it with [`scripts/hero.sh`](scripts/hero.sh).*

## Install

You need:

- **Python 3.12 or newer**, available as `python` on your `PATH`. An activated virtual environment works, and its packages are what your cells can import.
- **macOS or Linux.** The kernel talks over a Unix socket, so Windows is not supported.

### Download a release

Prebuilt archives for Linux and macOS (amd64 and arm64) are published on the [Releases page](https://github.com/fntune/turbobook/releases) once a version is tagged. Until the first release is out, build from source below.

```bash
VERSION=v0.1.0                     # pick a version from the Releases page
OS=linux ARCH=amd64                # or OS=darwin, ARCH=arm64
NAME=turbobook_${VERSION}_${OS}_${ARCH}
curl -LO https://github.com/fntune/turbobook/releases/download/$VERSION/$NAME.tar.gz
curl -LO https://github.com/fntune/turbobook/releases/download/$VERSION/$NAME.tar.gz.sha256
sha256sum -c $NAME.tar.gz.sha256   # on macOS: shasum -a 256 -c $NAME.tar.gz.sha256
tar -xzf $NAME.tar.gz              # unpacks the binary and its runtime/ folder
export PATH="$PWD/$NAME:$PATH"     # add this to your shell profile to keep it
```

### Build from source

You also need **Go 1.24 or newer**.

```bash
git clone https://github.com/fntune/turbobook
cd turbobook
go build -o turbobook .            # builds ./turbobook
export PATH="$PWD:$PATH"           # add this to your shell profile to keep it
```

Either way, keep the binary next to its `runtime/` folder, because that is where turbobook looks for its Python runtime. Put the folder on your `PATH` rather than copying the binary somewhere else.

## Quick start

```bash
turbobook                          # splash screen: n for a new notebook, or pick a recent one
turbobook examples/demo.tb         # open a notebook (run this from the clone)
```

1. In a new notebook, press `a` to add a cell below the focused one. You land in insert mode.
2. Type `x = 41` and press `Ctrl+Enter` to run it.
3. Press `Esc` for vim normal mode, then `Ctrl+D` to leave the cell.
4. Press `a` again, type `x + 1` and run it. The kernel still knows `x`, so you get `42`.
5. Type `:w analysis.tb` to save, then `:q` to quit.

If your terminal can't send `Ctrl+Enter`, use `Ctrl+J`. All keys and commands are in [docs/keys.md](docs/keys.md).

## What you get

- **Vim that composes.** Operators take counts and motions, so `d2w`, `c$`, `y}` and `dt)` do what you expect, with vim's inclusive, exclusive and linewise rules.
- **A kernel that remembers.** One Python process stays up for the whole session, so variables, imports and loaded data carry over from cell to cell.
- **Run from anywhere.** `Ctrl+Enter` runs the focused cell whether you are moving between cells, typing or selecting.
- **Files that diff.** Notebooks are `.tb` files: indented JSON with a stable random ID per cell, so reordering or rerunning cells keeps `git diff` readable. See [docs/format.md](docs/format.md).
- **Small and local.** A single Go binary plus a Python runtime that uses only the standard library. Nothing to sign in to, and nothing left running after you quit.

## How it compares

- **Jupyter in a browser.** Jupyter has the ecosystem: rich output such as plots and HTML, widgets, many kernels and `.ipynb` everywhere. Vim editing comes from an extension. turbobook gives you less: Python only, text output only, its own file format. In return it runs in the terminal you already have open, and nothing needs the mouse.
- **Notebook plugins for vim and neovim.** These give you your own editor, config and plugins, which turbobook can't match. You assemble the setup yourself, usually on top of Jupyter. turbobook needs no configuration, but its vim is a reimplementation of a subset, not vim itself.
- **Other terminal notebooks.** Tools such as euporie and nbterm run Jupyter notebooks and kernels in the terminal. turbobook doesn't speak Jupyter. It starts from vim editing and its own small Python runtime instead.

If you need plots, other languages or `.ipynb` files, use one of those. If you want to stay in the terminal and edit cells with vim motions, try turbobook.

## Status

Working alpha. Vim editing, cell management, kernel execution and the `.tb` format work today. Text objects such as `iw` and `ip`, and undo, are not in yet. On the roadmap: code completion through a language server, SQL cells, and commands that write or fix a cell with AI.

<details>
<summary>How it works</summary>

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

</details>

## Development

```bash
go vet ./...                       # static checks
go test ./...                      # Go unit tests
python -m pip install pytest       # once, for the runtime tests
python -m pytest                   # Python runtime tests (runtime/tests)
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for the full workflow and [SECURITY.md](SECURITY.md) to report a vulnerability.

## License

MIT. See [LICENSE](LICENSE).
