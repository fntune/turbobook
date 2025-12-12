# Turbobook: Terminal Notebook

> **MVP Focus**: Speed + Vim + Quality
> **Runtime**: Custom `turbobook-runtime` + JSON IPC (not Jupyter protocol)
> **Jupyter**: Import/export bridge only (80% practical fidelity)
> **v1.0 Scope**: Core (P1) → Editor+LSP (P2) → SQL (P3) → AI (P4)
> **Platforms**: macOS only (Phase 1-3)
> **Distribution**: Requires Python, install via cargo/brew/releases

---

## Key Learnings from Research

### What We Got Right
- **JSON over YAML**: Deepnote's YAML creates noisy diffs. Our JSON `.tb` is correct.
- **Optional outputs**: `:w` vs `:w!` is better than always-inline.
- **Vim-native**: Terminal-first means simpler metadata, keyboard-driven.

### What We Changed
- **Runtime**: Custom `turbobook-runtime` + JSON IPC (not Jupyter wire protocol)
- **Tabular data**: Arrow by default (not pandas) - faster, zero-copy slicing
- **Data handoff**: Python writes Arrow files, Rust reads directly (no IPC serialization)
- **Display**: Rust-side virtual scroll for large outputs (no truncation, no limits)
- **Jupyter compat**: Import/export bridge only, 80% practical fidelity
- **Concurrency**: One cell + cancellable queue (not parallel)
- **State**: No cross-session persistence (fresh on open, persist within session)
- **SQL**: Remote DB connections (90% use case), not DuckDB for local DataFrames
- **Widgets**: Tiny scope (text, select, slider) - not ipywidgets recreation
- **Testing**: Small automated suite (.tb parser, IPC) - not manual only
- **Startup**: Relaxed to <500ms (was <100ms)

---

## Rust ↔ Python Division of Labor

```
┌─────────────────────────────────────────────────────────────────┐
│                        RUST (turbobook binary)                  │
├─────────────────────────────────────────────────────────────────┤
│ TUI Layer           │ Render cells, vim motions, widgets       │
│ Runtime Manager     │ Spawn turbobook-runtime, JSON IPC        │
│ Execution Queue     │ One cell at a time, Ctrl+C cancellation  │
│ Arrow Reader        │ Read Arrow files directly (arrow-rs)     │
│ Output Display      │ Virtual scroll, formatting, slice cache  │
│ File I/O            │ .tb JSON, .ipynb import/export           │
│ Code Generation     │ SQL cell → Python code with _tb calls    │
└─────────────────────────────────────────────────────────────────┘
                              │ JSON (control) + Arrow files (data)
                              ▼
┌─────────────────────────────────────────────────────────────────┐
│                 PYTHON (turbobook-runtime)                      │
├─────────────────────────────────────────────────────────────────┤
│ Execution Engine    │ exec() user code, capture stdout/stderr  │
│ State Management    │ globals dict, fresh per session          │
│ Arrow Output        │ Write Arrow IPC files, send reference    │
│ SQL Execution       │ _tb.execute_sql() → pyarrow.Table        │
│ Input Handling      │ _tb.input(), _tb.select(), _tb.slider()  │
└─────────────────────────────────────────────────────────────────┘
```

### Data Flow: Arrow Handoff

```
Python executes SQL          Rust displays
        │                         │
        ▼                         │
  pyarrow.Table                   │
        │                         │
        ▼                         │
  Write to /tmp/tb/*.arrow        │
        │                         │
        ▼                         │
  Send reference ─────────────────►  mmap Arrow file
  {"type": "arrow_ref",           │  with arrow-rs
   "path": "...",                 │
   "rows": 5000000}               ▼
                              Format slices
                              Virtual scroll
                              All display in Rust
```

**Key principle**: Python writes data to Arrow files, Rust reads directly. No data serialization over IPC.

### Rust Arrow Reader

```rust
use arrow::ipc::reader::FileReader;
use arrow::record_batch::RecordBatch;
use std::fs::File;

pub struct ArrowOutput {
    path: PathBuf,
    num_rows: usize,
    num_cols: usize,
    schema: Vec<ColumnInfo>,
    reader: Option<FileReader<File>>,  // Lazy open
    col_widths: Vec<usize>,            // Cached from sample
}

impl ArrowOutput {
    /// Get formatted rows for viewport (zero-copy slice)
    pub fn get_viewport(&mut self, start: usize, count: usize) -> Vec<String> {
        let reader = self.ensure_reader();
        // Read only batches overlapping viewport, format visible rows
    }

    /// Compute column widths from first 1000 rows (cached)
    fn compute_col_widths(&mut self) { /* sample-based estimation */ }
}

pub enum Output {
    Arrow(ArrowOutput),                    // Tables - Rust reads directly
    Stream { name: String, text: String }, // stdout/stderr - inline
    Image { path: PathBuf, mime: String }, // Figures - Rust reads directly
    Error { ename: String, evalue: String, traceback: Vec<String> },
    Plain { text: String },                // Simple values
}
```

### Virtual Scroll (Rust-side)

```
┌─ Output ─────────────────────────────────────────┐
│ Arrow Table: 5,000,000 rows × 20 cols (1.2 GB)   │
│ ┌────┬──────────┬────────┬─────────────┐        │
│ │ id │ name     │ email  │ created_at  │ ...    │
│ ├────┼──────────┼────────┼─────────────┤        │
│ │ 1  │ Alice    │ a@...  │ 2025-01-01  │        │ ◄─┐
│ │ 2  │ Bob      │ b@...  │ 2025-01-02  │        │   │ viewport
│ │ 3  │ Charlie  │ c@...  │ 2025-01-03  │        │ ◄─┘
│ └────┴──────────┴────────┴─────────────┘        │
│ Rows 1-50 of 5,000,000  [j/k scroll] [o pager]  │
└──────────────────────────────────────────────────┘

Keybindings in output area:
- j/k: scroll viewport (Rust reads new slice from Arrow)
- /: search (Rust-side Arrow compute filtering)
- o: open in external pager
- y: yank visible rows
```

### File Lifecycle

```
/tmp/turbobook/{session_id}/
├── {cell_id}_{var}.arrow     # SQL results (Arrow IPC)
├── {cell_id}_fig_{n}.png     # Matplotlib figures
└── ...

Cleanup:
- Cell re-run: delete old files for that cell
- Session end: rm -rf /tmp/turbobook/{session_id}
- Manual: :cache clear
```

### IPC Protocol Spec (v1.0)

**Framing**: Length-prefixed JSON (handles multiline strings, base64 images)
```
Content-Length: 42\r\n
\r\n
{"id": "abc", "type": "execute", "code": "x"}
```

**Startup Handshake**:
```json
// Python → Rust (on startup, before any requests)
{"type": "ready", "version": "1.0", "pid": 12345}
```

**Requests (Rust → Python)**:
```json
{"id": "abc", "type": "execute", "code": "print('hello')"}
{"id": "abc", "type": "input_reply", "value": "Alice"}
{"type": "shutdown"}
// Interrupt: SIGINT to worker process PID, not a message
```

**Responses (Python → Rust)**:
```json
// Status (sent at start and end of execution)
{"id": "abc", "type": "status", "state": "busy"}
{"id": "abc", "type": "status", "state": "idle"}

// Streams (stdout/stderr, may be multiple)
{"id": "abc", "type": "stream", "name": "stdout", "text": "hello\n"}
{"id": "abc", "type": "stream", "name": "stderr", "text": "warning\n"}

// Results (last expression value, like IPython Out[n])
{"id": "abc", "type": "execute_result", "data": {"text/plain": "42"}}

// Arrow table reference (Rust reads file directly)
{"id": "abc", "type": "arrow_ref", "path": "/tmp/tb/abc_events.arrow", "rows": 5000000, "cols": 20, "bytes": 1200000000, "var": "events", "schema": [{"name": "id", "type": "int64"}, {"name": "name", "type": "utf8"}]}

// Image reference (Rust reads file directly)
{"id": "abc", "type": "image_ref", "path": "/tmp/tb/abc_fig.png", "mime": "image/png", "width": 800, "height": 600}

// Errors (user code exceptions)
{"id": "abc", "type": "error", "ename": "ValueError", "evalue": "bad input", "traceback": ["line 1", "line 2"]}

// Protocol errors (malformed request, internal bug)
{"type": "protocol_error", "message": "unknown message type: foo"}

// Input request (widget prompt, keyed by execution id)
{"id": "abc", "type": "input_request", "prompt": "Name?", "widget": "text"}
{"id": "abc", "type": "input_request", "prompt": "Choose:", "widget": "select", "options": ["a", "b"]}
```

**Interrupt Model**:
```
┌─────────────────────────────────────────────────────────────────┐
│ Main Runtime Process                                            │
│   - Reads requests from stdin                                   │
│   - Writes responses to stdout                                  │
│   - Spawns worker process for each execute                      │
│   - Relays input_request/input_reply between worker and Rust    │
└─────────────────────────────────────────────────────────────────┘
         │ fork/spawn                    │ SIGINT/SIGKILL
         ▼                               ▼
┌─────────────────────────────────────────────────────────────────┐
│ Worker Process                                                  │
│   - Runs exec(code, globals)                                    │
│   - Can be killed cleanly without crashing main runtime         │
│   - Communicates with main via pipe                             │
└─────────────────────────────────────────────────────────────────┘
```

**No artificial limits**:
- Virtual scroll handles any size output
- User sees current viewport, scrolls to see more
- Data lives in Arrow files, not IPC messages
- Disk/RAM usage is user's responsibility
- Ctrl+C to interrupt if needed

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
  "turbobook": "1.0",
  "metadata": {
    "created_at": "2025-12-09T10:00:00Z",
    "modified_at": "2025-12-09T10:30:00Z",
    "default_lang": "python",
    "title": "Analysis"
  },
  "integrations": ["prod", "staging"],
  "cells": [
    {
      "id": "abc123",
      "type": "code",
      "lang": "python",
      "source": "import pandas as pd\ndf = pd.read_csv('data.csv')",
      "sort_key": "a0",
      "meta": {
        "exec_count": 1,
        "exec_ms": 234,
        "exec_at": "2025-12-09T10:15:00Z",
        "source_hash": "sha256:...",
        "collapsed": false
      },
      "outputs": [
        {"type": "stream", "name": "stdout", "text": "Loading data...\n"},
        {"type": "execute_result", "data": {"text/plain": "DataFrame(100 rows × 5 cols)", "text/html": "<table>..."}}
      ]
    },
    {
      "id": "def456",
      "type": "sql",
      "source": "SELECT * FROM users WHERE active = true",
      "sort_key": "a1",
      "meta": {
        "connection": "prod",
        "into": "users",
        "exec_ms": 892,
        "error": null
      },
      "outputs": [
        {"type": "arrow_ref", "file": "outputs/def456_users.arrow",
         "rows": 5000000, "cols": 5, "var": "users",
         "summary": "pyarrow.Table: 5,000,000 rows × 5 cols"}
      ]
    },
    {
      "id": "ghi789",
      "type": "markdown",
      "source": "# Results\n\nAnalysis of active users.",
      "sort_key": "a2"
    }
  ]
}
```

**Key fields:**
- `sort_key`: Base-36 for stable insertion
- `meta.exec_ms`: Execution timing
- `meta.source_hash`: Detect changes
- `meta.connection`: SQL integration reference
- `meta.into`: Result variable name
- `meta.error`: Error info if cell failed (null if success)

**Outputs Schema:**
```json
{
  "outputs": [
    // Stream (stdout/stderr) - always inline
    {"type": "stream", "name": "stdout", "text": "hello\n"},

    // Small results - inline
    {"type": "execute_result", "data": {"text/plain": "42"}},

    // Arrow tables - reference to external file
    {"type": "arrow_ref", "file": "outputs/cell_abc_users.arrow",
     "rows": 5000000, "cols": 20, "var": "users",
     "summary": "pyarrow.Table: 5,000,000 rows × 20 cols"},

    // Images - reference to external file
    {"type": "image_ref", "file": "outputs/cell_abc_fig0.png",
     "width": 800, "height": 600},

    // Error - inline
    {"type": "error", "ename": "ValueError", "evalue": "...", "traceback": ["..."]}
  ]
}
```

**Save modes:**
- `:w` - save without outputs (clean for git)
- `:w!` - save with outputs → creates `{notebook}_outputs/` directory

**Directory structure with `:w!`:**
```
analysis.tb
analysis_outputs/
├── cell_abc_users.arrow    # 5M row table
├── cell_def_fig0.png       # matplotlib figure
└── ...
```

**On load:**
- Check if referenced files exist
- If missing: show "[output unavailable - re-run cell]"
- If present: Rust reads Arrow/PNG directly for display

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

## Python Runtime (`turbobook-runtime`)

```python
# pip install turbobook-runtime
# deps: pyarrow, sqlalchemy

import sys
import json
import os
import ast
import traceback
import itertools
import multiprocessing as mp
from io import StringIO
from contextlib import redirect_stdout, redirect_stderr

class TurbobookRuntime:
    def __init__(self):
        self.globals = {'_tb': self}
        self._engines = {}
        self._session_id = os.environ.get('TB_SESSION_ID', 'default')
        self._real_stdout = sys.stdout
        self._real_stdin = sys.stdin
        self._worker = None
        self._worker_pipe = None

    # === Length-prefixed framing ===

    def _read_message(self):
        """Read length-prefixed JSON: Content-Length: N\\r\\n\\r\\n{json}"""
        try:
            header = self._real_stdin.readline()
            if not header:
                return None
            if not header.startswith("Content-Length:"):
                self._send_protocol_error(f"Expected Content-Length, got: {header[:50]}")
                return None
            length = int(header.split(":")[1].strip())
            self._real_stdin.readline()  # blank line
            data = self._real_stdin.read(length)
            return json.loads(data)
        except json.JSONDecodeError as e:
            self._send_protocol_error(f"Invalid JSON: {e}")
            return None
        except Exception as e:
            self._send_protocol_error(str(e))
            return None

    def _send(self, msg: dict):
        """Write length-prefixed JSON."""
        data = json.dumps(msg)
        self._real_stdout.write(f"Content-Length: {len(data)}\r\n\r\n{data}")
        self._real_stdout.flush()

    def _send_protocol_error(self, message: str):
        self._send({'type': 'protocol_error', 'message': message})

    # === Main loop ===

    def run(self):
        self._send({'type': 'ready', 'version': '1.0', 'pid': os.getpid()})

        while True:
            msg = self._read_message()
            if msg is None:
                continue
            if msg['type'] == 'execute':
                self._execute_in_worker(msg['id'], msg['code'])
            elif msg['type'] == 'input_reply':
                if self._worker_pipe:
                    self._worker_pipe.send(msg)
            elif msg['type'] == 'shutdown':
                break

    # === Worker process for interruptible execution ===

    def _execute_in_worker(self, req_id: str, code: str):
        """Run in subprocess. Rust sends SIGINT to worker PID for interrupt."""
        parent_conn, child_conn = mp.Pipe()
        self._worker_pipe = parent_conn

        worker = mp.Process(
            target=_worker_main,
            args=(child_conn, dict(self.globals), self._engines, self._session_id, req_id, code)
        )
        worker.start()

        self._send({'id': req_id, 'type': 'status', 'state': 'busy'})

        try:
            while True:
                if parent_conn.poll(0.1):
                    msg = parent_conn.recv()
                    if msg.get('_internal') == 'done':
                        self.globals.update(msg.get('globals_update', {}))
                        break
                    elif msg.get('_internal') == 'input_request':
                        # Forward to Rust, wait for reply, send back to worker
                        self._send(msg['payload'])
                        # Reply comes via main loop → input_reply → worker_pipe
                    else:
                        self._send(msg)  # Forward output to Rust

                if not worker.is_alive():
                    exit_code = worker.exitcode
                    if exit_code != 0:
                        self._send({'id': req_id, 'type': 'error',
                                   'ename': 'WorkerCrash',
                                   'evalue': f'Worker exited with code {exit_code}',
                                   'traceback': []})
                    break
        finally:
            worker.join(timeout=1)
            if worker.is_alive():
                worker.kill()
            self._send({'id': req_id, 'type': 'status', 'state': 'idle'})
            self._worker_pipe = None

    # === SQL with streaming Arrow write ===

    def sql(self, query: str, connection: str, into: str = 'result') -> "pyarrow.Table":
        """Execute SQL, stream to Arrow file, return Table."""
        import pyarrow as pa
        from pyarrow import ipc
        from sqlalchemy import text

        engine = self._get_engine(connection)
        # Include cell_id to avoid overwrites across cells
        cell_id = os.environ.get('TB_CELL_ID', req_id[:8])
        path = f"/tmp/turbobook/{self._session_id}/{cell_id}_{into}.arrow"
        os.makedirs(os.path.dirname(path), exist_ok=True, mode=0o700)

        with engine.connect() as conn:
            result = conn.execution_options(stream_results=True).execute(text(query))
            columns = list(result.keys())

            # Stream rows in batches, write to Arrow incrementally
            batch_size = 10000
            first_batch = list(itertools.islice(result, batch_size))

            if not first_batch:
                table = pa.table({c: [] for c in columns})
                self._write_arrow_and_notify(path, table, into)
                return table

            # Infer schema from first batch
            schema = self._infer_schema(columns, first_batch)

            with pa.OSFile(path, 'wb') as sink:
                writer = ipc.new_file(sink, schema)
                row_count = 0

                # Write first batch
                writer.write_batch(self._rows_to_batch(first_batch, columns, schema))
                row_count += len(first_batch)

                # Stream remaining batches
                batch = []
                for row in result:
                    batch.append(row)
                    if len(batch) >= batch_size:
                        writer.write_batch(self._rows_to_batch(batch, columns, schema))
                        row_count += len(batch)
                        batch = []

                if batch:
                    writer.write_batch(self._rows_to_batch(batch, columns, schema))
                    row_count += len(batch)

                writer.close()

        # Send reference to Rust
        self._send_arrow_ref(path, row_count, columns, schema, into)

        # Lazy load for Python namespace
        table = pa.ipc.open_file(path).read_all()
        self.globals[into] = table
        return table

    def _get_engine(self, connection: str):
        if connection not in self._engines:
            from sqlalchemy import create_engine
            config = json.loads(os.environ[f"TB_CONN_{connection.upper()}"])
            self._engines[connection] = create_engine(
                config['url'], pool_pre_ping=True, **config.get('params', {}))
        return self._engines[connection]


# === Worker process entry point ===

def _worker_main(pipe, globals_dict, engines, session_id, req_id, code):
    """Runs in child process. Can be SIGINT'd by Rust."""
    import pyarrow as pa

    runtime = TurbobookRuntime()
    runtime.globals = globals_dict
    runtime.globals['_tb'] = runtime
    runtime._engines = engines
    runtime._session_id = session_id
    runtime._worker_pipe = pipe  # For sending outputs

    def send(msg):
        pipe.send(msg)

    stdout_capture = StringIO()
    stderr_capture = StringIO()

    try:
        with redirect_stdout(stdout_capture), redirect_stderr(stderr_capture):
            _execute_cell(code, runtime.globals, req_id, send)
    except KeyboardInterrupt:
        send({'id': req_id, 'type': 'error', 'ename': 'Interrupted',
              'evalue': 'Execution interrupted', 'traceback': []})
    except Exception as e:
        send({'id': req_id, 'type': 'error', 'ename': type(e).__name__,
              'evalue': str(e), 'traceback': traceback.format_exception(type(e), e, e.__traceback__)})

    # Send captured streams
    if stdout_capture.getvalue():
        send({'id': req_id, 'type': 'stream', 'name': 'stdout', 'text': stdout_capture.getvalue()})
    if stderr_capture.getvalue():
        send({'id': req_id, 'type': 'stream', 'name': 'stderr', 'text': stderr_capture.getvalue()})

    # Return updated globals (only picklable values)
    safe_globals = {k: v for k, v in runtime.globals.items()
                    if k != '_tb' and not k.startswith('_') and _is_picklable(v)}
    pipe.send({'_internal': 'done', 'globals_update': safe_globals})


def _execute_cell(code: str, globals_dict: dict, req_id: str, send):
    """AST-based execution: handle 'x=1; x' correctly."""
    tree = ast.parse(code, mode='exec')

    if not tree.body:
        return

    last = tree.body[-1]

    # Execute all statements except last
    if len(tree.body) > 1:
        exec_tree = ast.Module(body=tree.body[:-1], type_ignores=[])
        exec(compile(exec_tree, '<cell>', 'exec'), globals_dict)

    # If last is expression, eval and emit result
    if isinstance(last, ast.Expr):
        result = eval(compile(ast.Expression(body=last.value), '<cell>', 'eval'), globals_dict)
        if result is not None:
            # Check if it's an Arrow table
            import pyarrow as pa
            if isinstance(result, pa.Table):
                # Already handled by sql() - just display summary
                send({'id': req_id, 'type': 'execute_result',
                      'data': {'text/plain': f"pyarrow.Table: {result.num_rows} rows × {result.num_columns} cols"}})
            else:
                send({'id': req_id, 'type': 'execute_result',
                      'data': {'text/plain': repr(result)}})
    else:
        exec(compile(ast.Module(body=[last], type_ignores=[]), '<cell>', 'exec'), globals_dict)


def _is_picklable(obj):
    import pickle
    try:
        pickle.dumps(obj)
        return True
    except:
        return False


if __name__ == '__main__':
    TurbobookRuntime().run()
```

**Generated code for SQL cell:**
```python
# @prod → users
users = _tb.sql('''SELECT * FROM users WHERE active = true''', 'prod', into='users')
users  # displays Arrow table summary, Rust shows virtual scroll
```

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

**Approach: Hybrid (Single struct + Event channel)**

```rust
struct App {
    state: AppState,
    notebook: Notebook,
    kernel: KernelClient,
    lsp: Option<LspClient>,
    ai: AiClient,
    rx: mpsc::Receiver<Event>,
}

enum Event {
    Key(KeyEvent),
    KernelOutput(CellId, Output),
    LspDiagnostics(Vec<Diagnostic>),
    AiResponse(String),
    Tick,
}

impl App {
    async fn run(&mut self) {
        loop {
            self.render()?;
            let event = self.rx.recv().await?;
            self.handle_event(event)?;
        }
    }
}
```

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
✓ Rust TUI renders cells (ratatui)
✓ Basic vim: hjkl, i, Esc, J/K between cells
✓ Custom turbobook-runtime (JSON-over-stdin IPC)
✓ Single execution + cancellable queue + Ctrl+C
✓ Text + DataFrame output (tabulate)
✓ Read/write .tb JSON
✓ .ipynb import (code + markdown + text outputs)
✓ Ctrl+Enter execute, Shift+Enter execute+next
✓ :w save, :q quit, :e open
✓ Unit tests: .tb parser, IPC protocol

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
✓ Cell ops (dd, yy, p, o, O)
✓ Syntax highlighting (tree-sitter)
✓ LSP integration (pylsp)
  - Smart autocomplete
  - Hover docs (K)
  - Go-to-definition (gd)
  - Error diagnostics
✓ Markdown cells with live preview
✓ .ipynb import/export
✓ Cell folding (zc, zo)
```

### Phase 3: SQL
```
✓ connections.toml parsing
✓ TB_CONN_* env var generation
✓ turbobook-runtime Python package
✓ SQL cells with @connection syntax
✓ → varname result assignment
✓ Schema sidebar (Ctrl+b) + fuzzy finder
✓ :connect, :schema commands
```

### Phase 4: AI + Polish
```
✓ Claude API integration
✓ Schema-aware SQL generation
  - AI sees database schema
  - \ag "show revenue by region" → correct SQL
  - Suggests JOINs based on foreign keys
✓ Basic AI actions
  - \ae explain, \ag generate, \af fix
✓ Kitty graphics for matplotlib
✓ Output scrolling/truncation
✓ Rich status bar
✓ Catppuccin Macchiato theme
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
RUST ──JSON-RPC──► pylsp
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
   User: \ag show total orders by user name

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

### AI (`\` leader)
| Key | Action |
|-----|--------|
| `\ae` | Explain |
| `\ag` | Generate |
| `\af` | Fix error |
| `\ac` | Chat panel |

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
├── Cargo.toml
├── src/
│   ├── main.rs
│   ├── app.rs
│   ├── tui.rs
│   ├── notebook.rs
│   ├── editor/
│   │   ├── mod.rs
│   │   ├── buffer.rs
│   │   └── vim.rs
│   ├── kernel/
│   │   ├── mod.rs
│   │   ├── ipc.rs         # JSON IPC protocol
│   │   └── backend.rs     # KernelBackend trait
│   ├── output/
│   │   ├── mod.rs
│   │   ├── arrow.rs       # Arrow file reader (arrow-rs)
│   │   ├── display.rs     # Virtual scroll, formatting
│   │   └── cache.rs       # Output file lifecycle
│   └── format/
│       ├── tb.rs
│       └── ipynb.rs
├── runtime/
│   ├── pyproject.toml     # deps: pyarrow, sqlalchemy
│   └── turbobook_runtime/
│       ├── __init__.py    # TurbobookRuntime class
│       └── sql.py         # execute_sql → Arrow
└── config/
    └── default.toml
```

---

## KernelBackend Abstraction

Future-proofing: trait allows adding Jupyter backend later for "exotic" notebooks.

```rust
#[async_trait]
pub trait KernelBackend: Send {
    /// Start the kernel process
    async fn start(&mut self) -> Result<()>;

    /// Execute code, returns immediately, outputs via channel
    async fn execute(&mut self, id: &str, code: &str) -> Result<()>;

    /// Send interrupt signal to running execution
    async fn interrupt(&mut self) -> Result<()>;

    /// Graceful shutdown
    async fn shutdown(&mut self) -> Result<()>;

    /// Channel for receiving kernel outputs
    fn output_rx(&self) -> &mpsc::Receiver<KernelOutput>;
}

pub struct TurbobookBackend { /* custom runtime, v1 */ }
pub struct JupyterBackend { /* ipykernel via ZMQ, future */ }
```

---

## Testing Requirements

Automated test suite (~300 lines pytest + Rust tests):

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

### Format Tests (Rust)
```rust
#[test]
fn test_tb_roundtrip() { /* parse → serialize → parse == original */ }

#[test]
fn test_tb_empty_notebook() { /* empty cells array */ }

#[test]
fn test_tb_unicode() { /* emoji, CJK in source */ }

#[test]
fn test_ipynb_import_code() { /* basic code cell */ }

#[test]
fn test_ipynb_import_warns_unsupported() { /* raw cell warns */ }
```

### Integration Tests
```rust
#[tokio::test]
async fn test_kernel_lifecycle() {
    /* spawn → ready → execute → shutdown */
}

#[tokio::test]
async fn test_kernel_crash_recovery() {
    /* worker dies → error → respawn → works again */
}
```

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
| **Runtime** | Custom `turbobook-runtime` + JSON-over-stdin | Months saved vs Jupyter wire protocol |
| **Tabular data** | Arrow (not pandas) by default | Faster, less memory, zero-copy slicing |
| **Data handoff** | Arrow files, Rust reads directly | No IPC serialization overhead |
| **Display** | Rust-side virtual scroll | Python writes data, Rust formats |
| **Jupyter compat** | Import/export bridge (80% practical) | Code, markdown, basic outputs only |
| **State persistence** | No cross-session persistence | Fresh on open, persist within session |
| **Concurrency** | One cell + cancellable queue | Parallel = high complexity, low gain |
| **SQL engine** | Python codegen (native dialects) | 90% use case is remote DBs |
| **Credentials** | Config file + env vars | `password_cmd` for power users |
| **Variable naming** | Explicit `into:` field | Predictable, works for complex queries |
| **Polyglot** | Isolated + explicit share | No namespace collision magic |
| **Widgets** | Tiny: text, select, slider (state+events) | Not ipywidgets recreation |
| **Cell ordering** | Base-36 sort_key | Git-friendly diffs |
| **State mgmt** | Hybrid (struct + events) | Idiomatic Rust TUI |
| **Vim** | Full motions (helix-based extraction) | Popular ops, not from scratch |
| **LSP** | Yes, in Phase 2 | Basic editing works without |
| **AI** | Online only (Claude API) | Simplifies implementation |
| **Testing** | Small automated suite (.tb, SQL, IPC) | Prevent regressions |
| **Platforms** | macOS only (Phase 1-3) | Focus, skip cross-platform |
| **Startup** | <500ms acceptable | Can include syntax highlighting |
| **Timeline** | Quality first, no deadline | Get architecture right |
