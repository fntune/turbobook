# Agent Instructions (turbobook)

- After making any code changes, run `pnpm build` and `pnpm link --global` so the `turbobook` command uses the latest build.
- `ink` repo is available at `../ink/` (readme: `../ink/readme.md`).
- If you change `../ink`, rebuild it with `pnpm -C ../ink build`.
- Python runtime lives in `./turbobook_runtime` (repo root). If runtime isn't auto-detected, set `TURBOBOOK_RUNTIME` to the repo root.
