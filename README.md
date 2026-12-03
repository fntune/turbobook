# turbobook

**Run Python notebook cells in your terminal, with vim motions.**

Jupyter wants a browser tab and a mouse. turbobook is a Go binary and a small Python runtime that keep a live kernel behind a vim-style editor, in the terminal you already have open. No browser, no server, no account, and no Python packages to install.

[Quick start](#quick-start) · [Keys](docs/keys.md) · [File format](docs/format.md) · [Limits](#limits)

[![CI](https://github.com/fntune/turbobook/actions/workflows/ci.yml/badge.svg)](https://github.com/fntune/turbobook/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

The [native Mac notebook and Rust terminal](docs/native-notebook.md) share a live Python session with the agent CLI, VS Code, and Zed. Build the Mac app with `./scripts/bundle-mac.sh`. The quick start and limits below are for the Go terminal editor.

![turbobook with three Python cells run, their output shown under each cell, and the last cell open in vim normal mode](docs/hero.svg)

*A real session, captured with tmux in a 100x22 terminal on [`examples/demo.tb`](examples/demo.tb). Look at cell 3: it uses `p50` from cell 2, because all three cells ran in one kernel. The status line shows vim normal mode after `3w`. Re-render it with [`scripts/hero.sh`](scripts/hero.sh).*

## Quick start

You need **Go 1.24 or newer**, **Python 3.12 or newer** available as `python` on your `PATH`, and **macOS or Linux**.

```bash
git clone https://github.com/fntune/turbobook && cd turbobook
go build -o turbobook .            # the binary finds its Python runtime in runtime/ next to it
export PATH="$PWD:$PATH"           # keep the binary beside runtime/; don't copy it elsewhere
```

**Verify:** run `turbobook examples/demo.tb`, then press `Ctrl+J`, `j`, `Ctrl+J`, `j`, `Ctrl+J`. Cell 3 should show `(2, [42, 90])`, as in the picture above. Quit with `:q!`.

```bash
python --version                   # must say 3.12 or newer; turbobook runs exactly this python
turbobook                          # splash screen: n for a new notebook, or pick a recent one
turbobook examples/demo.tb         # open a notebook; Ctrl+J (or Ctrl+Enter) runs the focused cell
```

Your first notebook, from the splash screen:

1. Press `n`, then `a` to add a cell. You land in insert mode.
2. Type `x = 41` and press `Ctrl+J` to run it.
3. Press `Esc` for normal mode, then `Ctrl+D` to leave the cell.
4. Press `a`, type `x + 1` and run it. The kernel still knows `x`, so you get `42`.
5. `:w analysis.tb` saves the notebook with its outputs, and `:q` quits. Reopening a saved file needs a one-line fix for now, see [Limits](#limits).

Every key and command is in [docs/keys.md](docs/keys.md).

<details>
<summary>Prebuilt archives (none published yet)</summary>

The release workflow builds archives for **linux/amd64, linux/arm64, darwin/amd64 and darwin/arm64** when a `v*` tag is pushed, each with a SHA-256 checksum. No version has been tagged yet, so build from source for now. Once one is out on the [Releases page](https://github.com/fntune/turbobook/releases):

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

</details>

## What you get

- **Vim that composes.** Operators take counts and motions, so `d2w`, `c$`, `y}` and `dt)` do what you expect, with vim's inclusive, exclusive and linewise rules.
- **A kernel that remembers.** One Python process stays up for the session, so variables, imports and loaded data carry over from cell to cell.
- **Run from any mode.** `Ctrl+J` runs the focused cell whether you are moving between cells, typing or selecting.
- **Files that diff.** A `.tb` notebook is indented JSON with a stable random ID per cell, so moving or rerunning a cell changes only its own lines. See [docs/format.md](docs/format.md).
- **Your packages.** Cells import whatever the active `python` can import, so an activated virtual environment becomes your notebook's environment.

## turbobook or Jupyter

Jupyter has the ecosystem: plots and HTML output, widgets, many kernels, and `.ipynb` support everywhere. Vim editing there comes from an extension. turbobook gives you less: Python only, text output only, its own file format. In return, nothing needs the mouse and you never leave the terminal.

If you want your own vim or neovim config, a notebook plugin for your editor will suit you better, usually on top of Jupyter. turbobook's vim is a reimplementation of a subset, with no configuration. Terminal notebooks such as euporie and nbterm run Jupyter kernels and `.ipynb` files in the terminal. turbobook doesn't speak Jupyter.

## How it works

The Go binary draws the UI with Bubble Tea. On start it runs `python -m turbobook_runtime` from the `runtime/` folder next to the binary (or `runtime/` in the current directory), and the two talk over a Unix socket in a temporary directory. Messages are JSON-RPC with `Content-Length` framing. The runtime uses only the Python standard library. It runs every cell in one shared namespace, captures stdout and stderr, and sends back the `repr()` of the cell's last expression as its result.

The vim layer is pure functions: each key press maps the current state and buffer to a new state, a new buffer and an action, and the UI carries out the action. That keeps the editor testable with plain Go unit tests.

Diagram of the two processes:

```
turbobook (Go binary)
├── Bubble Tea UI          event loop and rendering
├── vim layer              (VimState, Buffer, key) → (VimState, Buffer, Action)
├── kernel client          starts the runtime, talks over a Unix socket
└── .tb format             versioned JSON, stable cell IDs

Python runtime (child process, runtime/turbobook_runtime)
└── socket server          execute · ready · shutdown
```

## Limits

- **Saved notebooks don't reopen yet.** Saving writes each cell's `type` as an empty string, and the loader only accepts `"code"`, so opening a file turbobook saved fails with `type must be "code"`. Saving also drops `metadata.created`. Until that is fixed, repair a file with `sed -i 's/"type": ""/"type": "code"/' analysis.tb` (on macOS, `sed -i ''` instead of `sed -i`).
- **You can't stop a running cell.** There is no interrupt key, and `Ctrl+C` quits turbobook instead. If you quit while a cell runs, its Python process keeps going until the cell ends.
- **Output arrives when the cell finishes**, not line by line as it prints.
- **Text only.** Results show as `repr()`. No plots, images, HTML or widgets.
- **Python only, no `.ipynb`.** There is no import from or export to Jupyter.
- **A vim subset.** No undo, no text objects such as `iw` and `ip`, and no `.` repeat.
- **macOS and Linux only**, because the kernel uses a Unix socket.
- **`python` must be on your `PATH`.** turbobook doesn't fall back to `python3`. Where only `python3` exists, activate a virtual environment first.

## Privacy

turbobook opens no network connections. It writes your `.tb` files, a recent-files list at `~/.turbobook/recent.json`, and a socket in a temporary directory. Your own cells can do anything Python can.

## Status

**Working alpha** for macOS and Linux. Vim editing, cell management, kernel execution and the `.tb` format work today, with the limits above. Planned: code completion through a language server, SQL cells, and commands that write or fix a cell with AI.

## Contributing · License

CI runs `go vet ./...`, `go test ./...`, `go build` and `python -m pytest` (after `python -m pip install pytest`). See [CONTRIBUTING.md](CONTRIBUTING.md) for the workflow and [SECURITY.md](SECURITY.md) to report a vulnerability.

MIT. See [LICENSE](LICENSE).
