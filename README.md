# turbobook (TypeScript + Ink)

Turbobook is an Ink-based terminal UI that talks to the Python runtime in `./turbobook_runtime` over a length‑prefixed JSON IPC protocol.

## Requirements

- Node `>=20`
- Python (`python` or `python3`)

## Run

```sh
pnpm install
pnpm dev
```

To run the compiled JS build:

```sh
pnpm build
pnpm start
```

If the runtime is not found automatically, set:

```sh
export TURBOBOOK_RUNTIME=/absolute/path/to/turbobook
```

## Controls

- `Shift+Enter` / `Alt+Enter`: run & next (TUI) / run (REPL; advances after completion)
- `Ctrl+Enter`: run & stay
- `Esc`: leave insert mode / leave editor (when in NORMAL)
- Vim basics: `i`, `a`, `h/j/k/l`, `w/b`, `dd`, `cc`, `u`, `Ctrl+R`
- `Ctrl+G`: toggle REPL/TUI view (`Ctrl+T` may be intercepted by macOS terminals as “SIGINFO”)
- `:` commands: `:w`, `:q`, `:wq`, `:e`
- `Ctrl+C`: interrupt (when running)
- `Ctrl+D`: quit

Terminal note: some terminals send `Shift+Enter` as `Alt+Enter`. Turbobook treats `Alt+Enter` as “run & next” and also enables kitty/CSI‑u where available to disambiguate modified keys.

Keyboard protocol: turbobook enables kitty keyboard protocol with `TB_KITTY_FLAGS=9` (disambiguate + report all keys) so Shift+Enter can be received as CSI‑u on terminals that support it. Override with `TB_KITTY_FLAGS=1` (safer legacy-ish mode) or `TB_KITTY_FLAGS=0` to disable.

Debugging: run with `--debug-keys` (or set `TB_DEBUG_KEYS=1`) to show raw key input + parsed events and log them to `/tmp/turbobook-keys.log` (optionally tweak `TB_ESC_TIMEOUT_MS`).
