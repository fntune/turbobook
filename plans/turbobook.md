# Turbobook: Terminal Notebook

> **MVP Focus**: Speed + Vim + Quality
> **Runtime**: Custom `turbobook-runtime` + JSON IPC (not Jupyter protocol)
> **Jupyter**: Import/export bridge only (80% practical fidelity)
> **v1.0 Scope**: Core (P1) → Editor+LSP (P2) → SQL (P3) → AI (P4)
> **Platforms**: macOS only (Phase 1-3)
> **Distribution**: Requires Node + Python, install via npm/brew/releases

---

## Key Learnings from Research

### What We Got Right
- **JSON over YAML**: Deepnote's YAML creates noisy diffs. Our JSON `.tb` is correct.
- **Optional outputs**: `:w` vs `:w!` is better than always-inline.
- **Vim-native**: Terminal-first means simpler metadata, keyboard-driven.

### What We Changed
- **Runtime**: Custom `turbobook-runtime` + JSON IPC (not Jupyter wire protocol)
- **Tabular data**: Text-first output (e.g. `tabulate` when available) in Phase 1
- **Data handoff**: All outputs are length-prefixed JSON messages (no Arrow/file refs in v1)
- **Display**: Ink renders cells + outputs in-terminal (Phase 1); richer/virtualized viewers are a later phase
- **Jupyter compat**: Import/export bridge only, 80% practical fidelity
- **Concurrency**: One cell + cancellable queue (not parallel)
- **State**: No cross-session persistence (fresh on open, persist within session)
- **SQL**: Remote DB connections (90% use case), not DuckDB for local DataFrames
- **Widgets**: Tiny scope (text, select, slider) - not ipywidgets recreation
- **Testing**: Small automated suite (.tb parser, IPC) - not manual only
- **Startup**: Relaxed to <500ms (was <100ms)

---

## TypeScript (Ink) ↔ Python Division of Labor

```
┌─────────────────────────────────────────────────────────────────┐
│                   NODE/TS (turbobook CLI, Ink)                  │
├─────────────────────────────────────────────────────────────────┤
│ Ink UI              │ Render cells, status bar, REPL/TUI views  │
│ Keyboard/Vim        │ Key parsing + vim-ish editor state        │
│ Notebook model      │ Cells, buffers, outputs, .tb read/write   │
│ Kernel client       │ Spawn Python runtime, JSON IPC, Ctrl+C    │
└─────────────────────────────────────────────────────────────────┘
                              │ length-prefixed JSON
                              ▼
┌─────────────────────────────────────────────────────────────────┐
│                 PYTHON (turbobook-runtime)                      │
├─────────────────────────────────────────────────────────────────┤
│ Execution Engine    │ AST-based exec/eval, capture stdout/stderr│
│ State Management    │ globals dict (persists within session)    │
│ Output formatting   │ Basic text/plain formatting (Phase 1)     │
│ User API            │ `_tb` placeholder (Phase 1: minimal)      │
└─────────────────────────────────────────────────────────────────┘
```

### Data Flow: Execute

```
Ink UI sends execute          Python executes
        │                         │
        ▼                         │
  {"type":"execute",              │
   "id":"<cell_id>",             │
   "code":"..."}                 ▼
                              stdout/stderr captured
                              last expr formatted
        │                         │
        ▼                         │
  {"type":"stream"|"execute_result"|"error", ...}
        │                         │
        ▼                         │
Ink UI appends outputs       (single runtime process)
```

**Key principle**: Keep IPC small and predictable: Python sends display-ready text in Phase 1.

### Output Handling (Phase 1)

- **Streams**: `stdout` / `stderr` collected and emitted as `stream`
- **Last expression**: emitted as `execute_result` (`text/plain`)
- **Exceptions**: emitted as `error` with traceback

### Large Outputs (future)

```
Phase 1 shows outputs inline.

Later we can add:
- paging / truncation controls
- file-backed outputs (e.g. Arrow) + viewport rendering
- search/yank in output pane
```

### Temp Files / Cache (future)

Phase 1 does not rely on temp files for outputs. If we add file-backed outputs later, define:

- per-session temp dir (e.g. `/tmp/turbobook/{session_id}/`)
- cleanup policy (on exit, and on cell re-run)

### IPC Protocol Spec (v1.0)

**Framing**: Length-prefixed JSON (handles multiline strings, base64 images)
```
Content-Length: 42\r\n
\r\n
{"id": "abc", "type": "execute", "code": "x"}
```

**Startup Handshake**:
```json
// Python → Node/Ink (on startup, before any requests)
{"type": "ready", "version": "1.0", "pid": 12345, "session_id": "..."}
```

**Requests (Node/Ink → Python)**:
```json
{"id": "abc", "type": "execute", "code": "print('hello')"}
{"type": "shutdown"}
```

Interrupt: `SIGINT` to the runtime PID (not a message).

**Responses (Python → Node/Ink)**:
```json
// Status (sent at start and end of execution)
{"id": "abc", "type": "status", "state": "busy"}
{"id": "abc", "type": "status", "state": "idle"}

// Streams (stdout/stderr, may be multiple)
{"id": "abc", "type": "stream", "name": "stdout", "text": "hello\n"}
{"id": "abc", "type": "stream", "name": "stderr", "text": "warning\n"}

// Results (last expression value, like IPython Out[n])
{"id": "abc", "type": "execute_result", "data": {"text/plain": "42"}}

// Errors (user code exceptions)
{"id": "abc", "type": "error", "ename": "ValueError", "evalue": "bad input", "traceback": ["line 1", "line 2"]}

// Protocol errors (malformed request, internal bug)
{"type": "protocol_error", "message": "unknown message type: foo"}
```

**Interrupt Model**:
```
Phase 1: single Python process.

Node sends SIGINT to the runtime PID to interrupt execution.

Future: move execution into a worker subprocess for more robust cancellation.
```

**Phase 1 limits**:
- Outputs are text-based and sent after execution completes (captured stdout/stderr)
- Ctrl+C interrupts via SIGINT

### Kernel Lifecycle

**Spawn**:
```bash
PYTHONUNBUFFERED=1 \
TB_SESSION_ID='abc123' \
TB_CONN_PROD='{"url":"..."}' \
python -m turbobook_runtime
```
- `TB_SESSION_ID`: Unique per session, used for temp file paths
- `TB_CONN_*`: Database connections as JSON
- Wait for `ready` message (timeout: 5s)
- If no ready, kill process and show error

**Health Check**:
- If no response for 30s during idle, assume dead
- v1: No heartbeat, just timeout on execute

**Restart Policy**:
- Worker crash during exec → send error, respawn worker
- Main runtime crash → full restart, show error to user
- 3 crashes in 60s → stop retrying, require manual restart

**Mid-Exec Crash**:
- Worker dies → `{"id": "abc", "type": "error", "ename": "RuntimeCrash", "evalue": "execution interrupted"}`
- TUI shows error, runtime respawns for next cell

### State Semantics

- **Session**: From `turbobook notebook.tb` to `:q`
- **Fresh on open**: Globals dict empty when session starts
- **Persist within session**: Variables survive across cell executions
- **No cross-session persistence**: Close → reopen = fresh state (no pickle)
- **No init code (v1)**: Activate venv before launching turbobook
- **Note**: Worker process forks globals each exec (slow for large sessions, drops unpicklable objects)

---

## File Format (.tb)

```json
{
  "version": 1,
  "metadata": {
    "title": "Analysis"
  },
  "cells": [
    {
      "id": "abc123",
      "type": "code",
      "source": "print('hello')\n1 + 1",
      "meta": {"collapsed": false, "exec_count": 1, "exec_ms": 12},
      "outputs": [
        {"type": "stream", "name": "stdout", "text": "hello\n"},
        {"type": "execute_result", "data": {"text/plain": "2"}}
      ]
    },
    {
      "id": "def456",
      "type": "markdown",
      "source": "# Notes\n\nSome context.",
      "meta": {"collapsed": false},
      "outputs": []
    }
  ]
}
```

**Key fields:**
- `version`: file format version (currently `1`)
- `meta.exec_ms`: Execution timing (optional)
- `meta.exec_count`: Execution counter (optional)
- `meta.collapsed`: UI hint

**Outputs Schema:**
```json
{
  "outputs": [
    // Stream (stdout/stderr) - always inline
    {"type": "stream", "name": "stdout", "text": "hello\n"},

    // Small results - inline
    {"type": "execute_result", "data": {"text/plain": "42"}},

    // Error - inline
    {"type": "error", "ename": "ValueError", "evalue": "...", "traceback": ["..."]}
  ]
}
```

**Save modes:**
- `:w` - save `.tb` (currently persists cell outputs inline)

**On load:**
- Check if referenced files exist
- If missing: show "[output unavailable - re-run cell]"
- If present: render inline outputs stored in the file

---

## Connection Config

```toml
# ~/.config/turbobook/connections.toml

[prod]
type = "postgres"
host = "prod-db.company.com"
port = 5432
database = "main"
user = "analyst"
password_env = "PROD_DB_PASSWORD"
ssl_mode = "require"

[staging]
type = "postgres"
host = "staging-db.company.com"
database = "main"
password_cmd = "op read 'op://vault/staging-db/password'"

[warehouse]
type = "snowflake"
account = "company-xy12345"
authenticator = "externalbrowser"
warehouse = "ANALYST_WH"

[local]
type = "duckdb"
path = ":memory:"
```

**At runtime:**
```bash
TB_CONN_PROD='{"url":"postgresql://analyst:***@prod-db.company.com:5432/main","params":{"sslmode":"require"}}'
```

---

## Python Runtime (`turbobook_runtime`)

The runtime lives in `./turbobook_runtime/` and is intentionally small:

- `protocol.py`: length-prefixed JSON framing + helpers (`ready`, `status`, `stream`, `execute_result`, `error`)
- `executor.py`: AST-based execution + stdout/stderr capture
- `runtime.py`: holds globals and exposes `_tb` (Phase 1: minimal)
- `main.py`: `python -m turbobook_runtime` entry point

---

## SQL Cell UX

```
╭─[3] sql @prod → users ──────────────────────────────────────╮
│ SELECT * FROM users                                          │
│ WHERE active = true                                          │
│ ORDER BY created_at DESC                                     │
│ LIMIT 100                                                    │
├──────────────────────────────────────────────────────────────┤
│ 100 rows × 5 cols  ⏱ 892ms                                  │
│ ┌────┬──────────┬────────┬─────────────┬────────┐           │
│ │ id │ name     │ email  │ created_at  │ active │           │
│ └────┴──────────┴────────┴─────────────┴────────┘           │
╰──────────────────────────────────────────────────────────────╯
```

**Commands:**
```
:connect prod       # Set default connection
:connections        # List available connections
:schema users       # Show table schema
:schema             # Fuzzy search all tables
```

---

## State Management

**Approach: React state + reducer + effect runner**

- `src/app.tsx` keeps a single `State` object
- `reduceKey()` returns `{nextState, effects}`
- side effects (spawn/execute/interrupt/save/load) are run after state update

**State layers:**
- **Ephemeral**: UI mode, undo stacks, LSP state
- **Persisted to .tb**: Cells, outputs (optional), metadata
- **Config files**: settings, connections
- **Cache**: DB schemas, LSP workspace

---

## Implementation Phases

### Phase 1: Core
```
MUST HAVE:
✓ Ink UI renders cells + outputs
✓ Vim-ish editor + navigation
✓ Python runtime (`turbobook_runtime`) + length-prefixed JSON IPC
✓ Single execution + Ctrl+C interrupt (SIGINT)
✓ Read/write `.tb`
✓ :w save, :q quit, :e open
✓ Unit tests: `.tb` parser + protocol framing

DEFER:
✗ Variable persistence (fresh sessions)
✗ Parallel execution
✗ Images/matplotlib
✗ Widgets
✗ Full .ipynb fidelity (attachments, rich metadata)
✗ SQL, LSP, AI, syntax highlighting
```

### Phase 2: Editor + LSP
```
✓ Full vim motions (w, b, e, 0, $, gg, G)
✓ Operators (d, c, y) with motions
✗ Cell ops (dd, yy, p, o, O) — x deletes cell, but no dd/yy/p
✓ Syntax highlighting (tree-sitter)
✓ LSP integration (pylsp)
  - Smart autocomplete
  - Hover docs (K)
  - Go-to-definition (gd)
  - Error diagnostics
✓ Markdown cells with live preview
✗ .ipynb import/export
✗ Cell folding (zc, zo)
```

### Phase 3: SQL
```
✗ connections.toml parsing
✗ TB_CONN_* env var generation
✓ turbobook-runtime Python package
✗ SQL cells with @connection syntax
✗ → varname result assignment
✗ Schema sidebar (Ctrl+b) + fuzzy finder
✗ :connect, :schema commands
```

### Phase 4: AI + Polish
```
✓ Claude Agent SDK integration (uses Claude Code login, no API key needed)
✓ Cursor-style AI shortcuts
  - Ctrl+K: Inline AI prompt (generate/fix code)
  - Ctrl+L: Chat sidebar (40 char, persistent conversation)
  - Ctrl+Shift+L: Interleaved view (full-screen chat + cells timeline)
✓ Runtime introspection (context_snapshot for AI context)
✓ Schema-aware SQL generation (requires Phase 3)
  - AI sees database schema
  - Suggests JOINs based on foreign keys
✗ Kitty graphics for matplotlib (deferred)
✗ Output scrolling/truncation (deferred)
✓ Rich status bar
✗ Catppuccin Macchiato theme (deferred)
```

### Deferred to v2
- Animations
- Plugins (Lua)
- Collaboration (CRDT)
- Shell kernel
- Query caching
- Remote kernels

---

## LSP Integration

```
NODE ──JSON-RPC──► pylsp
       stdio
```

- Spawn pylsp subprocess
- Each cell is a "virtual document"
- Lazy start (on first Python cell focus)
- `--no-lsp` flag to disable

**Keybindings:**
- `Tab` / `Ctrl+Space` - autocomplete
- `K` - hover docs
- `gd` - go to definition
- `gr` - find references

---

## Schema-Aware AI

1. **Schema extraction** (on :connect)
   ```sql
   SELECT table_name, column_name, data_type
   FROM information_schema.columns
   ```

2. **Cached locally**
   ```
   ~/.cache/turbobook/schemas/prod.json
   ```

3. **AI context includes schema**
   ```
   User: [Ctrl+K] "show total orders by user name"

   AI sees: users(id, name), orders(user_id, amount)
   AI generates: SELECT u.name, COUNT(o.id)...
   ```

---

## Terminal UX

### Layout
```
╭─[1] markdown ───────────────────────────────────────────────╮
│ # Data Analysis                                              │
╰──────────────────────────────────────────────────────────────╯
╭─[2] python ● ───────────────────────────────────────────────╮ ← focused
│  1 │ import pandas as pd                                    │
│  2 │ df = pd.read_csv("sales.csv")                          │
├──────────────────────────────────────────────────────────────┤
│ Out[2]:  ⏱ 0.3s                                             │
│ ┌──────┬───────┬────────┐                                   │
│ │ id   │ name  │ revenue│                                   │
│ └──────┴───────┴────────┘                                   │
╰──────────────────────────────────────────────────────────────╯
├──────────────────────────────────────────────────────────────┤
│ NORMAL │ [2/3] │ python ● │ main │ 45MB │ analysis.tb       │
└──────────────────────────────────────────────────────────────┘
```

### Gutter Symbols
| Symbol | Meaning |
|--------|---------|
| `●` | Kernel idle, executed |
| `○` | Modified, not run |
| `◐◓◑◒` | Executing |
| `✓` | Success |
| `✗` | Error |

---

## REPL vs TUI Views

Turbobook has two views of the same notebook data:

### REPL View (`turbobook`)
- Bottom-up terminal style layout
- Current cell at bottom, history scrolls up
- Auto-creates new cell after execution
- Insert mode by default

### TUI View (`turbobook -t` or `turbobook file.tb`)
- Full notebook overview
- All cells visible, scrollable
- Normal mode by default

### View Switching
- `Ctrl+G` toggles between views (`Ctrl+T` may be intercepted by macOS terminals as SIGINFO)
- Same underlying `Notebook`/`Cell` data model
- Blocks accumulate in both modes

### CLI
```
turbobook              # REPL view (default)
turbobook -t           # TUI view
turbobook file.tb      # TUI view (opens file)
```

---

## Keybindings

### Cell Navigation
| Key | Action |
|-----|--------|
| `J` / `K` | Next/prev cell |
| `Ctrl+j/k` | Move cell |
| `o` / `O` | Insert cell below/above |
| `dd` | Delete cell |
| `yy` / `p` | Yank/paste cell |
| `zc` / `zo` | Collapse/expand |

### Execution
| Key | Action |
|-----|--------|
| `Ctrl+Enter` | Execute, stay |
| `Shift+Enter` | Execute, next |
| `Ctrl+c` | Interrupt |
| `Ctrl+G` | Toggle REPL ↔ TUI view (`Ctrl+T` may be intercepted by macOS terminals) |

### AI (Cursor-style)
| Key | Action |
|-----|--------|
| `Ctrl+K` | Inline AI prompt (generate/fix code) |
| `Ctrl+L` | Chat sidebar |
| `Ctrl+Shift+L` | Interleaved view (full-screen) |
| `y` | Insert last AI-generated code (in chat modes) |

---

## Conversion (.tb ↔ .ipynb)

### 80% Practical Mapping (v1)

| Jupyter (.ipynb) | Turbobook (.tb) | Notes |
|------------------|-----------------|-------|
| `code` cell | ✓ `code` | Direct map |
| `markdown` cell | ✓ `markdown` | Direct map |
| `raw` cell | ✗ Skip | Warn on import |
| `stream` output | ✓ `stream` | stdout/stderr |
| `execute_result` | ✓ `execute_result` | text/plain, text/html |
| `display_data` | ✓ `display_data` | image/png, text/* |
| `error` output | ✓ `error` | ename, evalue, traceback |
| `attachments` | ✗ Strip | Warn on import |
| `widgets` | ✗ Strip | Warn on import |
| `application/*` MIME | ✗ Strip | Keep text/plain fallback |
| Cell `id` | Regenerate | Use turbobook IDs |
| `execution_count` | → `exec_count` | |

### Unsupported (v1)

These features are intentionally not supported:
- `%matplotlib inline` and IPython magics → Use `_tb.figure()`, `_tb.timeit()`
- ipywidgets → Use `_tb.input()`, `_tb.select()`, `_tb.slider()`
- tqdm progress bars → Use `_tb.progress()`
- Raw cells
- Cell attachments
- Interactive widgets state

**.tb → .ipynb:**
```python
jupyter_cell.metadata["tb_source"] = original_cell  # for roundtrip
```

**.ipynb → .tb:**
```python
if "tb_source" in metadata:
    return metadata["tb_source"]  # lossless
else:
    return convert(cell)  # best effort, warn on unsupported
```

---

## Files to Create

```
turbobook/
├── src/
│   ├── cli.tsx
│   ├── app.tsx
│   ├── kernel-client.ts
│   ├── kernel-protocol.ts
│   ├── kernel-types.ts
│   ├── tb-format.ts
│   ├── notebook.ts
│   ├── buffer.ts
│   ├── vim.ts
│   └── keyboard-parser.ts
└── turbobook_runtime/
    ├── main.py
    ├── protocol.py
    ├── executor.py
    └── runtime.py
```

---

## KernelBackend Abstraction

Future-proofing: keep the UI decoupled from the execution backend.

Phase 1 uses `KernelClient` (Python subprocess + JSON IPC). Later we can introduce a `KernelBackend` interface in TypeScript to support alternate backends (e.g. Jupyter).

---

## Testing Requirements

Automated test suite (Vitest + Python tests):

### IPC Tests (Python)
```python
def test_ready_handshake():
    """Runtime sends ready message on startup"""

def test_execute_stdout():
    """print() captured as stream message"""

def test_execute_result():
    """Last expression emitted as execute_result"""

def test_execute_error():
    """Exception produces error message with traceback"""

def test_interrupt_cpu_bound():
    """SIGINT interrupts while True loop"""

def test_interrupt_sleep():
    """SIGINT interrupts time.sleep()"""

def test_input_request_reply():
    """_tb.input() sends request, resumes on reply"""

def test_protocol_error():
    """Malformed JSON produces protocol_error"""
```

### Format Tests (TypeScript)
```ts
test('tb roundtrip', () => { /* loadTbFile → saveTbFile → loadTbFile */ })
test('tb unicode', () => { /* emoji, CJK in source */ })
```

### Integration Tests

- Spawn runtime → ready → execute → shutdown
- Interrupt running cell with SIGINT

---

## Known Limitations (v1)

| Limitation | Behavior | Future Fix |
|------------|----------|------------|
| **Stdout buffering** | `print()` output sent at end of cell, not streamed | Live forwarding via pipe redirect |
| **Worker globals** | Each exec forks with `dict(globals)` - slow for large sessions, drops unpicklable objects | Persistent worker process |
| **Type inference** | SQLAlchemy→Arrow type mapping may fail on decimals, timezones, JSON/arrays | Per-dialect type map |
| **LSP cross-cell** | Each cell is separate virtual doc - misses cross-cell symbols | Combined shadow file |
| **Schema dialects** | `information_schema.columns` query may differ for Snowflake/BigQuery | Per-dialect schema queries |

These are acceptable for MVP. Document clearly for users.

---

## Decisions Finalized

| Decision | Choice | Rationale |
|----------|--------|-----------|
| **UI** | TypeScript + React + Ink | Fast iteration, no Rust TUI layer |
| **Runtime** | Custom `turbobook_runtime` + JSON-over-stdin | Small surface area, easy to debug |
| **Tabular data** | Text-first (Phase 1) | Keep protocol simple; iterate on UX |
| **Data handoff** | JSON IPC messages | Avoid file protocols until needed |
| **Jupyter compat** | Import/export bridge (80% practical) | Code, markdown, basic outputs only |
| **State persistence** | No cross-session persistence | Fresh on open, persist within session |
| **Concurrency** | One cell + cancellable queue | Parallel = high complexity, low gain |
| **SQL engine** | Python codegen (native dialects) | 90% use case is remote DBs |
| **Credentials** | Config file + env vars | `password_cmd` for power users |
| **Variable naming** | Explicit `into:` field | Predictable, works for complex queries |
| **Polyglot** | Isolated + explicit share | No namespace collision magic |
| **Widgets** | Tiny: text, select, slider (state+events) | Not ipywidgets recreation |
| **Cell ordering** | Base-36 sort_key | Git-friendly diffs |
| **State mgmt** | React state + reducer | Simple + testable |
| **Vim** | Full motions (helix-based extraction) | Popular ops, not from scratch |
| **LSP** | Yes, in Phase 2 | Basic editing works without |
| **AI** | Claude Agent SDK (uses Claude Code login) | No API key needed, Cursor-style shortcuts |
| **Testing** | Small automated suite (.tb, SQL, IPC) | Prevent regressions |
| **Platforms** | macOS only (Phase 1-3) | Focus, skip cross-platform |
| **Startup** | <500ms acceptable | Can include syntax highlighting |
| **Timeline** | Quality first, no deadline | Get architecture right |
