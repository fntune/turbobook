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
cargo build --locked --release --bin turbobook
```

### Python worker and end-to-end integration tests

Run the Python suite at the repository root. Set `TURBOBOOK_TEST_BINARY` to select the executable under test. CI uses the release build for the integration tests so the 12-second limit on commands with 65 MiB of saved output applies to the same build profile that users download. Rust tests still use the debug build.

```bash
# Full Python worker + CLI/session/stream/MCP/terminal suite via uv
export TURBOBOOK_TEST_BINARY="$PWD/target/release/turbobook"
uv run --no-project \
  --with pytest --with pandas --with polars --with matplotlib --with duckdb --with pyarrow \
  pytest

# Fast worker-only unit tests
uv run --no-project --with pytest --with matplotlib pytest runtime/tests/test_worker.py
```

If your active environment has the packages above, use `python -m pytest`. DuckDB requires PyArrow to read the Polars table in the SQL integration test.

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

Push a `v*` tag on a commit in `main` to publish a release. Use `v` followed by the full version from `Cargo.toml` and `desktop/Cargo.toml`. For a manual release, select `main` or the release tag in the **Release** workflow. Set `tag` to the existing release tag and set `dry_run` to `false`. The tag must point to the commit that runs the workflow. The workflow verifies the tag again before publication and stops if a release or draft already uses that tag.

A tag such as `v0.3.0-beta.1` creates a GitHub prerelease and keeps it out of the latest-release download. The Mac app uses `0.3.0` as the bundle version shown to users. The release tag and Cargo versions keep the full `0.3.0-beta.1` version.

The release requires the same Linux, macOS, and VS Code checks as pull requests. These checks run on the commit that produces the archives. A native Linux ARM64 runner extracts the CLI tarball, compares its Docker runtime recipe to the source file, and tests the extracted binary with Python 3.12. The workflow stops before signing if a check, build, or Linux ARM64 package test fails.

Run either rehearsal from **Actions → Release → Run workflow**.

| Inputs | Result |
|--------|--------|
| `dry_run: true`, `sign_mac: false` | Build the CLI archives and an ad-hoc Mac app archive. You can use any branch. |
| `dry_run: true`, `sign_mac: true` | Run all checks, then build, sign, notarize, and verify the Mac app on a clean runner. Select `main` or a `v*` tag on `main`. Leave `tag` empty on `main` to use the package version with `-dryrun` in the archive name. |

Download rehearsal results from the workflow run artifacts. The Linux ARM64 package test runs in both rehearsals. Neither rehearsal publishes a GitHub Release.

The `.github/workflows/release.yml` workflow builds and publishes:

- Rust CLI tarballs (`--locked --release`) for `darwin-arm64`, `linux-x86_64`, and `linux-arm64` (`turbobook-<tag>-<os>-<arch>.tar.gz`). Each tarball includes the Docker runtime recipe as `Dockerfile.runtime`.
- Native macOS app archive for Apple Silicon (`Turbobook-<tag>-darwin-arm64.app.zip`, packaged via `./scripts/bundle-mac.sh` and `ditto`)
- Combined SHA-256 `checksums.txt` across all release assets

Configure the GitHub environment `mac-release` with a required reviewer and deployment access for `main` and `v*` tags. Use repository rules to restrict release tag creation to trusted maintainers and block tag updates and deletions. Store Apple credentials only in this environment.

- Set `APPLE_DEVELOPER_IDENTITY` to the full Developer ID Application certificate name, including the team ID. Set `APPLE_CERT_P12` to the base64-encoded PKCS#12 certificate and private key. Set `APPLE_CERT_P12_PASSWORD` if the file has a password.
- For Apple notarization, set `APPLE_NOTARY_KEY` to the base64-encoded team API private key and set `APPLE_NOTARY_KEY_ID` and `APPLE_NOTARY_ISSUER_ID`. You can also use `APPLE_NOTARY_APPLE_ID`, `APPLE_NOTARY_PASSWORD`, and `APPLE_NOTARY_TEAM_ID` for Apple ID authentication with an app-specific password.

Set the public repository variables `TURBOBOOK_POSTHOG_KEY` and `TURBOBOOK_POSTHOG_HOST` to include the PostHog project configuration in release builds.

Set the public repository variable `APPLE_TEAM_ID` to the 10-character Developer ID team ID. The verification job uses this ID to check who signed the app and its helper.

After approval, the signing job signs the Mac app and its helper with Developer ID and hardened runtime. Apple must accept the notarization submission. The job attaches the notarization ticket to the app. This step is called stapling. It extracts the final ZIP and checks both signatures, the ticket, and Gatekeeper approval.

A separate GitHub-hosted Mac downloads that ZIP by its artifact ID and repeats those checks. It checks the bundle and CLI versions and runs the bundled demo notebook. The app must also open a live editor for that notebook. This job uses the extracted, signed helper as the binary in the standalone Mac CLI tarball. The unsigned rehearsal uses the ad-hoc app helper.

Assembly downloads the Mac ZIP by the same artifact ID. It compares the CLI in the staged tarball byte for byte with the helper in that ZIP. It also checks the SHA-256 digest of the staged Linux ARM64 archive against the digest from the runner that tested it. These checks must pass before assembly generates the release checksums. The publication job checks those checksums again before it creates the release.

If an asset upload fails and leaves a draft, confirm that the release for the tag is still a draft. Delete only that draft. Keep the tag at the same commit and run **Release** again with the tag selected and `dry_run` set to `false`.

By contributing, you agree that your contributions are licensed under the [MIT License](LICENSE).
