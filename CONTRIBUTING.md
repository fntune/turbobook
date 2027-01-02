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
cargo clippy --locked --no-default-features --all-targets -- -D warnings
cargo test --locked --no-default-features
# macOS only:
cargo clippy --locked --features mac-app-store --all-targets -- -D warnings
cargo test --locked --features mac-app-store
cargo build --locked --release --bin turbobook
```

### Python worker and end-to-end integration tests

Run the Python suite at the repository root. Set `TURBOBOOK_TEST_BINARY` to select the executable under test. CI uses the release build for the integration tests so the 12-second limit on commands with 65 MiB of saved output applies to the same build profile that users download. Rust tests still use the debug build.

```bash
# Full Python worker + CLI/session/stream/MCP/terminal suite via uv (pins live in requirements-test.txt)
export TURBOBOOK_TEST_BINARY="$PWD/target/release/turbobook"
uv run --no-project --with-requirements requirements-test.txt python -m pytest

# Fast worker-only unit tests
uv run --no-project --with pytest --with matplotlib --with ipython python -m pytest runtime/tests/test_worker.py
```

If your active environment has the packages above, use `python -m pytest` (or bare `pytest`, since `pyproject.toml` sets `pythonpath = ["."]`). DuckDB requires PyArrow to read the Polars table in the SQL integration test, IPython exercises the Colab/IPython chart and table formatters, and `requests` + `google-auth` exercise the personal Colab CLI HTTP and auth tests.

### Native macOS GPUI app (macOS)

```bash
cargo fmt --manifest-path desktop/Cargo.toml -- --check
cargo clippy --locked --manifest-path desktop/Cargo.toml --all-targets -- -D warnings
cargo test --locked --manifest-path desktop/Cargo.toml
cargo clippy --locked --manifest-path desktop/Cargo.toml --features mac-app-store --all-targets -- -D warnings
cargo test --locked --manifest-path desktop/Cargo.toml --features mac-app-store
cargo clippy --locked --manifest-path desktop/Cargo.toml --features scroll-benchmark --all-targets -- -D warnings
cargo clippy --locked --manifest-path desktop/Cargo.toml --features agent-benchmark --all-targets -- -D warnings
./scripts/bundle-mac.sh
```

### Release scripts and editor integrations

```bash
sh -n scripts/install.sh
for script in scripts/*.sh desktop/store/verify.sh; do
  bash -n "$script"
done

# VS Code extension
(cd integrations/vscode && pnpm install --frozen-lockfile && pnpm build && node scripts/unit.mjs)
```

## Where things live

| Path | What it is |
|------|------------|
| `src/main.rs`, `src/cli.rs`, `src/cli/branches.rs` | CLI entrypoint and subcommands (`session`, `cell`, `checkpoint`, `branch`, `eval`, `run`, `queue`, `review`, `watch`, `save`, `import`, `export`, `vars`, `connections`, `schema`, `complete`, `verify`, `recover`, `colab`, `drive`, `example`, `analytics`, `mcp`) |
| `src/session.rs`, `src/session/` | Shared live Python session daemon, delta event stream (`stream.rs`), branch/checkpoint state (`branches/`), execution history (`executions.rs`), explorations (`experiments.rs`), and agent reviews (`reviews.rs`) |
| `src/agent_runtime/` | Managed ACP and CLI coding-agent adapters (`codex`, `claude`, `agy`, `grok`, `fx`), thread storage, recovery, conversation forking, and hosted turn processes |
| `src/terminal/mod.rs`, `src/terminal/` | Inline terminal notebook UI (REPL and `Ctrl+G` Overview), syntax highlighter (`highlight.rs`), output renderer (`output.rs`), and `/` command palette (`palette.rs`) |
| `src/editor.rs` | Modal Vim editing state backed by `modalkit` |
| `src/mcp.rs`, `src/mcp/guided.rs` | External 40-tool MCP server (`turbobook mcp`) and 16-tool managed agent dispatcher (`--managed`) |
| `src/colab.rs`, `src/colab_forms.rs`, `src/drive.rs` | Google Colab runtime bridge, `#@param` form parser/rewriter, and Google Drive sync |
| `src/branches.rs`, `src/guided.rs`, `src/history.rs`, `src/hosting.rs` | Notebook branch/checkpoint models, agent approval policies, private execution history, and SSH remote session transport |
| `src/connections.rs`, `src/lsp.rs`, `src/export.rs`, `src/analytics.rs` | SQL connection registry and schema cache, Python LSP shadow-document host, multi-format exporter (`py`, `md`, `html`, `ipynb`), and opt-in PostHog analytics |
| `src/worker.rs` | Rust transport for the embedded Python worker |
| `src/storage.rs`, `src/ipynb.rs`, `src/journal.rs`, `src/protocol.rs` | `.tb` file format, `.ipynb` import/export, crash recovery journal, and wire protocol |
| `desktop/` | Native macOS GPUI app (`turbobook-mac`), `Info.plist`, Mac App Store assets (`store/`), and vendored GPUI patches (`vendor/`) |
| `runtime/turbobook_runtime/`, `runtime/Dockerfile` | Embedded Python execution worker (`worker.py`, stdlib-only core), shared SQL and deadline helpers (`sql_core.py`, `deadlines.py`), Colab HTTP/API/bridge/SQL modules and facade (`colab_http.py`, `colab_api.py`, `colab_bridge.py`, `colab_sql.py`, `colab_worker.py`), charts (`charts.py`), tables (`tables.py`), isolated explorations (`exploration.py`, `exploration_state.py`), checkpoints (`checkpoints.py`), and the Docker runtime recipe (`runtime/Dockerfile`) |
| `runtime/tests/` | Python worker, Colab, chart, exploration, and checkpoint unit tests |
| `tests/` | End-to-end integration tests for sessions, branches, Colab/Drive, guided agents, delta streaming, MCP, release scripts, desktop frame recording, SSH, and terminal PTY |
| `integrations/vscode/`, `integrations/zed/` | Editor adapters that attach to live shared sessions |
| `docs/` | Keybinding reference, `.tb` file format spec, agent reference (`llms.txt`), native notebook, agent workflow, branches, runtime connections, analytics, and GPUI performance docs |
| `scripts/` | CLI installer (`install.sh`), macOS bundling/icon/signing/store scripts (`bundle-mac.sh`, `build-mac-icon.sh`, `archive-mac-store.sh`, `export-mac-store.sh`, `sign-mac-*.sh`, `verify-mac-*.sh`, `test-mac-release.sh`), Linux packaging/tests (`package-cli.sh`, `package-linux-arm64.sh`, `test-linux-arm64-package.py`), SSH test (`test-ssh-host.py`), licenses (`install-licenses.sh`), release metadata (`release-metadata.py`), visuals (`ansi2svg.py`, `hero.sh`, `demo.py`), and desktop diagnostics (`desktop/`) |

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

The release requires the same Linux, macOS, and VS Code checks as pull requests. These checks run on the commit that produces the archives. Native Linux x86-64 and ARM64 runners extract their respective CLI tarballs, compare the packaged Docker runtime recipe to the source file, and test each extracted binary with Python 3.12. The workflow stops before signing if a check, build, or Linux package test fails.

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
- For Apple notarization on GitHub-hosted runners (`release.yml`), prefer `APPLE_NOTARY_KEY` (base64-encoded team API private key) with `APPLE_NOTARY_KEY_ID` and `APPLE_NOTARY_ISSUER_ID`. Legacy Apple ID authentication (`APPLE_NOTARY_APPLE_ID`, `APPLE_NOTARY_PASSWORD`, `APPLE_NOTARY_TEAM_ID`) is still supported as a fallback, but passes `--password` on the command line and logs a warning. When running `scripts/sign-mac-release.sh` directly on a local or pre-provisioned self-hosted macOS machine with an existing `xcrun notarytool store-credentials` keychain profile, you can alternatively authenticate with `APPLE_NOTARY_PROFILE` (and optional `APPLE_NOTARY_KEYCHAIN`); keychain profiles do not persist on ephemeral GitHub-hosted runners and are not wired into `release.yml`.

Set the public repository variables `TURBOBOOK_POSTHOG_KEY` and `TURBOBOOK_POSTHOG_HOST` to include the PostHog project configuration in release builds.

Set the public repository variable `APPLE_TEAM_ID` to the 10-character Developer ID team ID. The verification job uses this ID to check who signed the app and its helper.

After approval, the signing job signs the Mac app and its helper with Developer ID and hardened runtime. Apple must accept the notarization submission. The job attaches the notarization ticket to the app. This step is called stapling. It extracts the final ZIP and checks both signatures, the ticket, and Gatekeeper approval.

A separate GitHub-hosted Mac downloads that ZIP by its artifact ID and repeats those checks. It checks the bundle and CLI versions and runs the bundled demo notebook. The app must also open a live editor for that notebook. This job uses the extracted, signed helper as the binary in the standalone Mac CLI tarball. The unsigned rehearsal uses the ad-hoc app helper.

Assembly downloads the Mac ZIP by the same artifact ID. It compares the CLI in the staged tarball byte for byte with the helper in that ZIP. It also checks the SHA-256 digests of both staged Linux archives (`x86_64` and `arm64`) against the digests from the runners that tested them. These checks must pass before assembly generates the release checksums. The publication job checks those checksums again before it creates the release.

If an asset upload fails and leaves a draft, confirm that the release for the tag is still a draft. Delete only that draft. Keep the tag at the same commit and run **Release** again with the tag selected and `dry_run` set to `false`.

By contributing, you agree that your contributions are licensed under the [MIT License](LICENSE).
