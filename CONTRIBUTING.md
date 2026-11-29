# Contributing to turbobook

Thanks for helping. turbobook is a working alpha, so bug reports with clear steps to reproduce are as useful as code.

## Before you start

- For a bug, open an issue with the bug report form.
- For a new feature or a larger change, open a feature request first so you can agree on the approach before you write code.
- Small fixes (typos, docs, an obvious bug) can go straight to a pull request.

## Set up

You need Go 1.24 or newer, Python 3.12 or newer available as `python`, and macOS or Linux.

```bash
git clone https://github.com/fntune/turbobook
cd turbobook
go build -o turbobook .            # build the binary
./turbobook examples/demo.tb       # try it on the example notebook
```

## Run the checks

These are the same checks CI runs on every pull request:

```bash
go vet ./...                       # static checks
go test ./...                      # Go unit tests
go build -o turbobook .            # make sure it builds
python -m pip install pytest       # once
python -m pytest                   # Python runtime tests in runtime/tests
```

`pytest` reads its settings from `pyproject.toml`, so run it from the repository root.

## Where things live

| Path | What it is |
|------|------------|
| `main.go` | Entry point |
| `internal/vim` | The vim layer: pure functions from (state, buffer, key) to (state, buffer, action) |
| `internal/state` | App state and the reducer for each mode |
| `internal/ui` | Bubble Tea model, rendering and side effects |
| `internal/kernel` | Client that starts the Python runtime and talks to it over a Unix socket |
| `internal/buffer` | Text buffer |
| `internal/format` | The `.tb` file format and the recent-files list |
| `runtime/turbobook_runtime` | The Python runtime (standard library only) |
| `runtime/tests` | Python runtime tests |
| `docs/` | Key reference, file format, and the README image |
| `scripts/` | `hero.sh` and `ansi2svg.py`, which re-render `docs/hero.svg` |

## Making changes

- Keep the vim layer free of side effects, and add a test in `internal/vim/vim_test.go` for any new key or motion.
- Add or update tests for the code you change, Go or Python.
- Keep the Python runtime on the standard library.
- If you change keys, commands or the file format, update `docs/keys.md` or `docs/format.md` in the same pull request.
- If you change how the notebook looks, re-render the README image with `scripts/hero.sh` (needs `tmux`).

## Pull requests

- Branch from `main` and keep each pull request to one change.
- Fill in the pull request template, including the checks you ran.
- CI must pass before a pull request is merged.

## Releases

Maintainers cut a release by pushing a tag such as `v0.1.0`. The release workflow then builds archives for Linux and macOS (amd64 and arm64) and attaches them, with SHA-256 checksums, to a GitHub Release.

By contributing, you agree that your contributions are licensed under the [MIT License](LICENSE).
