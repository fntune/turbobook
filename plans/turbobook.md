# Turbobook: Terminal Notebook

> **MVP Focus**: Speed + Vim + Quality
> **v1.0 Scope**: Core (P1) → Editor+LSP (P2) → SQL (P3) → AI (P4)
> **Platforms**: macOS only (Phase 1-3)

## Key Learnings from Research

### What We Got Right
- **JSON over YAML**: Deepnote's YAML creates noisy diffs. Our JSON `.tb` is correct.
- **Optional outputs**: `:w` vs `:w!` is better than always-inline.
- **Vim-native**: Terminal-first means simpler metadata, keyboard-driven.

### What We Changed
- **Runtime**: Custom `turbobook-runtime` + JSON IPC (not Jupyter wire protocol)
- **Tabular data**: Text-first output in Phase 1
- **Jupyter compat**: Import/export bridge only, 80% practical fidelity
- **Concurrency**: One cell + cancellable queue (not parallel)
- **State**: No cross-session persistence
- **SQL**: Remote DB connections (90% use case), not DuckDB
- **Widgets**: Tiny scope (text, select, slider)
- **Startup**: Relaxed to <500ms (was <100ms)

## SQL Cell UX (concept)

- Connection syntax: `@prod`
- Result assignment: `→ varname`
- Commands: `:connect`, `:schema`

## REPL vs TUI Views (concept)

- REPL: Bottom-up, auto-new-cell, insert mode
- TUI: Full overview, normal mode
- Toggle between views

## AI Integration (concept)

- Inline AI prompt (generate/fix code)
- Chat sidebar
- Runtime introspection for context

## Deferred to v2

- Animations
- Plugins (Lua)
- Collaboration (CRDT)
- Shell kernel
- Query caching
- Remote kernels
