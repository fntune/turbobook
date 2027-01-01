## What this changes

<!-- One or two sentences: what changes for someone using turbobook, and why. -->

Fixes #

## Checks

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --locked --all-targets -- -D warnings`
- [ ] `cargo test --locked`
- [ ] `python -m pytest runtime/tests tests`
- [ ] Desktop (macOS, if applicable): `cargo fmt --manifest-path desktop/Cargo.toml -- --check && cargo clippy --locked --manifest-path desktop/Cargo.toml --all-targets -- -D warnings && cargo test --locked --manifest-path desktop/Cargo.toml`
- [ ] VS Code extension (if applicable): `(cd integrations/vscode && pnpm install --frozen-lockfile && pnpm build && node scripts/unit.mjs)`
- [ ] Tested by hand in a terminal or the Mac app (say which one below)

## Notes for review

<!-- Anything a reviewer should look at closely, and what you didn't test. -->

- [ ] Updated `docs/keys.md`, `docs/format.md`, `docs/llms.txt`, or `README.md` if keys, commands, MCP tools, or the file format changed
