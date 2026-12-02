# Contributing to turbobook

Thanks for helping. Bug reports with clear steps to reproduce are as useful as code.

## Before you start

- For a bug, open an issue using the bug report template.
- For a new feature or larger change, open a feature request first so we can align on the approach before writing code.
- Small fixes (typos, docs, targeted bug fixes) can go straight to a pull request.

## Development setup

Prerequisites:

- **Rust** via [rustup](https://rustup.rs/) — `rust-toolchain.toml` automatically selects Rust `1.99.0` with `clippy` and `rustfmt`.
- **Python 3.12+** and [`uv`](https://docs.astral.sh/uv/) (or a Python environment with `pytest`) for the Python worker and integration tests.
- **`tmux`** for end-to-end terminal PTY tests (`brew install tmux` on macOS, `sudo apt-get install -y tmux` on Debian/Ubuntu).
- **Xcode / Apple Command Line Tools** on Apple Silicon macOS if working on the native GPUI Mac app (`desktop/`).
- **Node 22 + pnpm 10** if working on the VS Code extension (`integrations/vscode/`).

Clone and build the Rust CLI:

```bash
git clone https://github.com/fntune/turbobook
cd turbobook
cargo build --locked
./target/debug/turbobook examples/demo.tb
```

On Apple Silicon macOS, build and launch the native GPUI app bundle:

```bash
./scripts/bundle-mac.sh
open desktop/target/bundle/Turbobook.app
```

## Run the checks

These mirror the checks CI runs on every pull request.

### Rust CLI, session daemon, and terminal UI

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked
```

### Python worker and end-to-end integration tests

`pytest` reads its test paths (`runtime/tests`, `tests`) from `pyproject.toml`, so run it from the repository root after `cargo build --locked`:

```bash
# Full Python worker + CLI/session/stream/MCP/terminal suite via uv
uv run --no-project \
  --with pytest --with pandas --with polars --with matplotlib \
  pytest

# Fast worker-only unit tests
uv run --no-project --with pytest --with matplotlib pytest runtime/tests/test_worker.py
```

(If you already have `pytest`, `pandas`, `polars`, and `matplotlib` installed in your active Python environment, `python -m pytest` works identically.)

### Native macOS GPUI app (macOS)

```bash
cargo fmt --manifest-path desktop/Cargo.toml -- --check
cargo clippy --locked --manifest-path desktop/Cargo.toml --all-targets -- -D warnings
cargo test --locked --manifest-path desktop/Cargo.toml
./scripts/bundle-mac.sh
```

### Release scripts and editor integrations

```bash
sh -n scripts/install.sh
bash -n scripts/bundle-mac.sh

# VS Code extension
(cd integrations/vscode && pnpm install --frozen-lockfile && pnpm build)
```

## Where things live

| Path | What it is |
|------|------------|
| `src/main.rs`, `src/cli.rs` | CLI entrypoint and subcommands (`session`, `cell`, `eval`, `run`, `queue`, `watch`, `save`, `import`, `export`, `verify`, `recover`, `mcp`) |
| `src/session.rs`, `src/session/` | Shared live Python session daemon and push delta event stream (`stream.rs`) |
| `src/terminal.rs`, `src/terminal/` | Inline terminal notebook UI, syntax highlighter (`highlight.rs`), output renderer (`output.rs`), and `/` command palette (`palette.rs`) |
| `src/editor.rs` | Modal Vim editing state backed by `modalkit` |
| `src/mcp.rs` | MCP server (`turbobook mcp`) for coding agents |
| `src/worker.rs` | Rust transport for the embedded Python worker |
| `src/storage.rs`, `src/ipynb.rs`, `src/journal.rs`, `src/protocol.rs` | `.tb` file format, `.ipynb` import/export, crash recovery journal, and wire protocol |
| `desktop/` | Native macOS GPUI app (`turbobook-mac`) and `Info.plist` |
| `runtime/turbobook_runtime/worker.py` | Embedded Python execution worker (standard library only; optional rich-output hooks for user packages) |
| `runtime/tests/` | Python worker unit tests |
| `tests/` | End-to-end integration tests for sessions, delta streaming, MCP, regressions, and terminal PTY |
| `integrations/vscode/`, `integrations/zed/` | Editor adapters that attach to live shared sessions |
| `docs/` | Keybinding reference, `.tb` file format spec, native notebook guide, and README visuals |
| `scripts/` | One-line CLI installer (`install.sh`), macOS bundle script (`bundle-mac.sh`), SVG renderer (`ansi2svg.py`), and desktop recovery checks (`desktop/`) |

## Making changes

- Keep `runtime/turbobook_runtime/worker.py` free of third-party runtime dependencies (standard library only, with optional rich display hooks when a user's Python environment has `pandas`, `polars`, or `matplotlib`).
- Add or update unit and integration tests (Rust and/or Python) for any behavior change.
- Update the relevant files in `docs/` (`docs/keys.md`, `docs/format.md`, `docs/native-notebook.md`) when changing keybindings, commands, CLI/MCP tools, or the notebook format.
- Keep `scripts/install.sh` strictly POSIX `sh` compatible (`#!/bin/sh`, zero bashisms).

## Pull requests

- Branch from `main` and keep each pull request focused on one change.
- Fill in the pull request template, including the checks you ran.
- All CI jobs (`notebook`, `desktop`, and `vscode`) must pass before merging.

## Releases

Maintainers cut a release by pushing a `v*` tag (for example `v1.0.0`), or test the pipeline beforehand using the **Release** workflow's `workflow_dispatch` trigger with `dry_run: true`.

The `.github/workflows/release.yml` workflow builds and publishes:

- Rust CLI tarballs (`--locked --release`) for `darwin-arm64`, `linux-x86_64`, and `linux-arm64` (`turbobook-<tag>-<os>-<arch>.tar.gz`)
- Native macOS app archive for Apple Silicon (`Turbobook-<tag>-darwin-arm64.app.zip`, packaged via `./scripts/bundle-mac.sh` and `ditto`)
- Combined SHA-256 `checksums.txt` across all release assets

When `APPLE_DEVELOPER_IDENTITY` and `APPLE_CERT_P12` (plus optional `APPLE_CERT_P12_PASSWORD`) repository secrets are configured, `Turbobook.app` is signed with Developer ID and hardened runtime; when `APPLE_NOTARY_KEY` / `APPLE_NOTARY_KEY_ID` / `APPLE_NOTARY_ISSUER_ID` (or `APPLE_NOTARY_APPLE_ID` / `APPLE_NOTARY_PASSWORD` / `APPLE_NOTARY_TEAM_ID`) are also set, it is notarized and stapled before archiving. Without Apple secrets, the workflow cleanly falls back to ad-hoc signing.

By contributing, you agree that your contributions are licensed under the [MIT License](LICENSE).
