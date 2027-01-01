# Turbobook Plan (Historical — February 2026)

> [!NOTE]
> **Historical planning document.** This note was written in February 2026 during the initial terminal MVP phase and is superseded by the shipped `v0.2.0` stable CLI and `v0.3.0-beta.22` CLI + native GPUI macOS app.
>
> **Current product & architecture docs:**
> - [README.md](../README.md) — overview, installation (`scripts/install.sh` intentionally tracks the latest stable `v0.2.0` release until `v0.3.0` GA), and quick start
> - [docs/native-notebook.md](../docs/native-notebook.md) — native GPUI Mac app, shared session daemon, rich outputs, and WAL crash recovery
> - [docs/agent-workflow.md](../docs/agent-workflow.md) — managed coding agents (`codex`, `claude`, `agy`, `grok`, `fx`), Explore sandboxes, and interactive charts
> - [docs/notebook-branches.md](../docs/notebook-branches.md) — checkpoints, notebook branches, and selective state transfer
> - [docs/runtime-connections.md](../docs/runtime-connections.md) — SSH remote hosts and Google Colab runtimes
> - [docs/llms.txt](../docs/llms.txt) — exact CLI & 40-tool MCP reference
> - [docs/gpui-notebook.md](../docs/gpui-notebook.md) — GPUI rendering measurements and performance investigations
> - [desktop/store/README.md](../desktop/store/README.md) — Mac App Store sandboxed build & submission guide
>
> **Open milestones & tracked issues:**
> - **`v0.3.0` GA release** — promote `v0.3.0-beta.x` (Colab, Drive, notebook branches, Explore, managed agents) to stable once audit remediation and verification complete.
> - **Desktop 120 FPS & frame delivery** — [FNT-522](https://linear.app/fntune/issue/FNT-522) (sustained 120 FPS across all workloads), [FNT-561](https://linear.app/fntune/issue/FNT-561) (text layout during fades), [FNT-566](https://linear.app/fntune/issue/FNT-566) (missing Metal display times), and [FNT-570](https://linear.app/fntune/issue/FNT-570) (ongoing performance & polish).
> - **Mac App Store distribution** — sandboxed Store build automation and App Review submission (`desktop/store/README.md`).
> - **Still deferred (post-v0.3 / v2)** — Lua plugins, real-time CRDT multi-user collaboration, Shell kernel, SQL query caching, and non-macOS desktop / Windows CLI support.

---

## Original February 2026 Notes (Archived)

> **MVP Focus**: Speed + Vim + Quality
> **v1.0 Scope**: Core (P1) → Editor+LSP (P2) → SQL (P3) → AI (P4)
> **Platforms**: macOS only (Phase 1-3)

### Key Learnings from Research

#### What We Got Right
- **JSON over YAML**: Deepnote's YAML creates noisy diffs. Our JSON `.tb` is correct.
- **Optional outputs**: `:w` vs `:w!` is better than always-inline.
- **Vim-native**: Terminal-first means simpler metadata, keyboard-driven.

#### What We Changed
- **Runtime**: Custom `turbobook-runtime` + JSON IPC (not Jupyter wire protocol)
- **Tabular data**: Text-first output in Phase 1
- **Jupyter compat**: Import/export bridge only, 80% practical fidelity
- **Concurrency**: One cell + cancellable queue (not parallel)
- **State**: No cross-session persistence *(superseded: WAL crash recovery, execution history, checkpoints/branches, and saved agent threads now shipped)*
- **SQL**: Remote DB connections (90% use case), not DuckDB *(superseded: DuckDB, SQLite, and configured remote SQL backends are now supported)*
- **Widgets**: Tiny scope (text, select, slider)
- **Startup**: Relaxed to <500ms (was <100ms)

### SQL Cell UX (concept)

- Connection syntax: `@prod`
- Result assignment: `→ varname`
- Commands: `:connect`, `:schema`

### REPL vs TUI Views (concept)

- REPL: Bottom-up, auto-new-cell, insert mode
- TUI: Full overview, normal mode
- Toggle between views

### AI Integration (concept)

- Inline AI prompt (generate/fix code)
- Chat sidebar
- Runtime introspection for context

### Deferred to v2

- Animations
- Plugins (Lua)
- Collaboration (CRDT)
- Shell kernel
- Query caching
- Remote kernels *(superseded: SSH remote hosts and Google Colab runtimes now shipped)*
