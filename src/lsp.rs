//! Combined shadow-document Python LSP host for Turbobook notebooks.
//!
//! Combines notebook code cells into a single virtual Python document delimited
//! by `# %% cell:<id>` markers, maintains O(log N) bidirectional coordinate
//! mapping between cell-local and shadow-document positions, discovers installed
//! Python language servers (`ty`, `basedpyright`, `pyright`, `pylsp`), and
//! speaks JSON-RPC 2.0 over stdio (`Content-Length` framing).

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    env, fs,
    io::{BufRead, BufReader, Write},
    os::unix::{ffi::OsStringExt, fs::PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    str::FromStr,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicI64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX_LSP_MESSAGE_BYTES: usize = 32 * 1024 * 1024;
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const SHADOW_FILENAME: &str = "__turbobook_shadow__.py";

/// Line span of a single notebook cell within a [`ShadowDocument`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CellSpan {
    pub cell_id: String,
    pub delimiter_line: u32,
    pub start_line: u32,
    pub line_count: u32,
}

impl CellSpan {
    /// Exclusive end line in shadow-document coordinates.
    pub fn end_line(&self) -> u32 {
        self.start_line + self.line_count
    }
}

/// Virtual Python document concatenating notebook cells with `# %% cell:<id>`
/// delimiters and providing O(log N) bidirectional position mapping.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ShadowDocument {
    text: String,
    spans: Vec<CellSpan>,
    index_by_id: HashMap<String, usize>,
    line_starts: Vec<usize>,
}

impl ShadowDocument {
    /// Build a shadow document from an ordered list of `(cell_id, source)` pairs.
    pub fn new(cells: Vec<(String, String)>) -> Self {
        let mut text = String::new();
        let mut spans = Vec::with_capacity(cells.len());
        let mut index_by_id = HashMap::with_capacity(cells.len());
        let mut line_starts = Vec::new();
        let mut cur_line: u32 = 0;

        for (cell_id, source) in cells {
            let clean_id: String = cell_id
                .chars()
                .map(|ch| if ch == '\n' || ch == '\r' { '_' } else { ch })
                .collect();

            let delimiter_line = cur_line;
            line_starts.push(text.len());
            text.push_str("# %% cell:");
            text.push_str(&clean_id);
            text.push('\n');
            cur_line += 1;

            let start_line = cur_line;
            let normalized = source.replace("\r\n", "\n");
            let mut line_count: u32 = 0;
            for line in normalized.split('\n') {
                line_starts.push(text.len());
                text.push_str(line);
                text.push('\n');
                line_count += 1;
            }
            cur_line += line_count;

            let idx = spans.len();
            index_by_id.insert(cell_id.clone(), idx);
            spans.push(CellSpan {
                cell_id,
                delimiter_line,
                start_line,
                line_count,
            });
        }

        Self {
            text,
            spans,
            index_by_id,
            line_starts,
        }
    }

    /// Convenience constructor from string slice pairs.
    pub fn from_cells<'a>(cells: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let owned = cells
            .into_iter()
            .map(|(id, src)| (id.to_owned(), src.to_owned()))
            .collect();
        Self::new(owned)
    }

    /// Combined virtual Python source text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Ordered cell line spans in this shadow document.
    pub fn spans(&self) -> &[CellSpan] {
        &self.spans
    }

    /// Number of cells included in the shadow document.
    pub fn cell_count(&self) -> usize {
        self.spans.len()
    }

    /// Total number of lines in the shadow document.
    pub fn line_count(&self) -> u32 {
        self.line_starts.len() as u32
    }

    /// Returns true if no cells are present.
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    /// Return the text of a 0-based shadow line without its trailing newline.
    pub fn line_str(&self, shadow_line: u32) -> Option<&str> {
        let idx = usize::try_from(shadow_line).ok()?;
        let start = *self.line_starts.get(idx)?;
        let end = self
            .line_starts
            .get(idx + 1)
            .copied()
            .unwrap_or(self.text.len());
        let slice = &self.text[start..end];
        Some(slice.strip_suffix('\n').unwrap_or(slice))
    }

    /// Map a cell-local `(local_line, local_col)` (0-based line, UTF-8 char column)
    /// to LSP `(shadow_line, shadow_col)` (0-based line, UTF-16 code unit column).
    pub fn cell_to_shadow(
        &self,
        cell_id: &str,
        local_line: usize,
        local_col: usize,
    ) -> Option<(u32, u32)> {
        let &idx = self.index_by_id.get(cell_id)?;
        let span = &self.spans[idx];
        let local_line_u32 = u32::try_from(local_line).ok()?;
        if local_line_u32 >= span.line_count {
            return None;
        }
        let shadow_line = span.start_line + local_line_u32;
        let line_text = self.line_str(shadow_line).unwrap_or("");
        let shadow_col = char_col_to_utf16(line_text, local_col);
        Some((shadow_line, shadow_col))
    }

    /// Map an LSP `(shadow_line, shadow_col)` (0-based line, UTF-16 code unit column)
    /// back to `(cell_id, local_line, local_col)` in O(log N) via binary search.
    ///
    /// Returns `None` for delimiter lines (`# %% cell:<id>`) or out-of-range lines.
    pub fn shadow_to_cell(
        &self,
        shadow_line: u32,
        shadow_col: u32,
    ) -> Option<(String, usize, usize)> {
        let pos = self
            .spans
            .partition_point(|span| span.start_line <= shadow_line);
        let span = self.spans.get(pos.checked_sub(1)?)?;
        let rel_line = shadow_line.checked_sub(span.start_line)?;
        if rel_line >= span.line_count {
            return None;
        }
        let line_text = self.line_str(shadow_line).unwrap_or("");
        let local_col = utf16_col_to_char(line_text, shadow_col);
        Some((span.cell_id.clone(), rel_line as usize, local_col))
    }

    /// Return the last valid `(local_line, line_char_len)` for a cell.
    fn cell_end_position(&self, cell_id: &str) -> Option<(usize, usize)> {
        let &idx = self.index_by_id.get(cell_id)?;
        let span = &self.spans[idx];
        let last_local_line = span.line_count.saturating_sub(1);
        let last_shadow_line = span.start_line + last_local_line;
        let line_len = self
            .line_str(last_shadow_line)
            .map(|line| line.chars().count())
            .unwrap_or(0);
        Some((last_local_line as usize, line_len))
    }
}

fn char_col_to_utf16(line: &str, char_col: usize) -> u32 {
    let mut utf16: usize = 0;
    let mut chars_seen: usize = 0;
    for ch in line.chars() {
        if chars_seen == char_col {
            return u32::try_from(utf16).unwrap_or(u32::MAX);
        }
        utf16 += ch.len_utf16();
        chars_seen += 1;
    }
    utf16 += char_col.saturating_sub(chars_seen);
    u32::try_from(utf16).unwrap_or(u32::MAX)
}

fn utf16_col_to_char(line: &str, utf16_col: u32) -> usize {
    let mut utf16_seen: u32 = 0;
    let mut char_pos: usize = 0;
    for ch in line.chars() {
        if utf16_seen >= utf16_col {
            return char_pos;
        }
        let width = ch.len_utf16() as u32;
        if utf16_seen + width > utf16_col {
            return char_pos;
        }
        utf16_seen += width;
        char_pos += 1;
    }
    char_pos + (utf16_col - utf16_seen) as usize
}

/// Outcome of waiting for version-matched LSP diagnostics.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DiagnosticsWaitResult {
    /// Version-matched `publishDiagnostics` arrived for the requested document version.
    Ready(HashMap<String, Vec<LspDiagnostic>>),
    /// Timed out (or the document advanced past the requested version) while the server is alive.
    Pending,
    /// The LSP server process exited or disconnected; callers should stop retrying.
    Closed,
}

/// Supported Python LSP backends.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LspBackend {
    #[default]
    Auto,
    Ty,
    #[serde(alias = "basedpyright")]
    BasedPyright,
    Pyright,
    Pylsp,
    Off,
}

impl LspBackend {
    const AUTO_ORDER: [Self; 4] = [Self::Ty, Self::BasedPyright, Self::Pyright, Self::Pylsp];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ty => "ty",
            Self::BasedPyright => "basedpyright",
            Self::Pyright => "pyright",
            Self::Pylsp => "pylsp",
            Self::Off => "off",
        }
    }

    fn binary_and_args(self) -> Option<(&'static str, &'static [&'static str])> {
        match self {
            Self::Ty => Some(("ty", &["server"])),
            Self::BasedPyright => Some(("basedpyright-langserver", &["--stdio"])),
            Self::Pyright => Some(("pyright-langserver", &["--stdio"])),
            Self::Pylsp => Some(("pylsp", &[])),
            Self::Auto | Self::Off => None,
        }
    }
}

impl std::fmt::Display for LspBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for LspBackend {
    type Err = anyhow::Error;

    fn from_str(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "ty" => Ok(Self::Ty),
            "basedpyright" | "based_pyright" | "based-pyright" => Ok(Self::BasedPyright),
            "pyright" => Ok(Self::Pyright),
            "pylsp" => Ok(Self::Pylsp),
            "off" | "none" | "disabled" => Ok(Self::Off),
            other => bail!("unknown LSP backend '{other}'"),
        }
    }
}

/// Resolved launch specification for an installed Python LSP server.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LspLaunch {
    pub backend: LspBackend,
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl LspLaunch {
    /// Create a custom launch specification (useful for tests or overrides).
    pub fn new(
        backend: LspBackend,
        program: impl Into<PathBuf>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            backend,
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
        }
    }
}

/// Discover an installed Python language server.
///
/// When `preferred` is [`LspBackend::Auto`], backends are checked in priority
/// order:
/// 1. `ty server`
/// 2. `basedpyright-langserver --stdio`
/// 3. `pyright-langserver --stdio`
/// 4. `pylsp`
///
/// Directories searched in order: active venv `bin/` (derived from `python`
/// and `VIRTUAL_ENV`), `~/.local/bin`, `/opt/homebrew/bin`, `/usr/local/bin`,
/// and `PATH`.
pub fn discover_lsp(preferred: LspBackend, python: Option<&Path>) -> Option<LspLaunch> {
    if preferred == LspBackend::Off {
        return None;
    }
    let dirs = candidate_search_dirs(python);
    discover_lsp_in_dirs(preferred, &dirs)
}

fn candidate_search_dirs(python: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = HashSet::new();

    let mut push_unique = |dir: PathBuf| {
        if !dir.as_os_str().is_empty() && seen.insert(dir.clone()) {
            dirs.push(dir);
        }
    };

    if let Some(py) = python
        && let Some(parent) = py.parent()
    {
        push_unique(parent.to_path_buf());
    }
    if let Some(venv) = env::var_os("VIRTUAL_ENV") {
        let bin = PathBuf::from(venv).join("bin");
        push_unique(bin);
    }
    if let Some(home) = env::home_dir() {
        push_unique(home.join(".local").join("bin"));
    }
    push_unique(PathBuf::from("/opt/homebrew/bin"));
    push_unique(PathBuf::from("/usr/local/bin"));
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            push_unique(dir);
        }
    }

    dirs
}

fn discover_lsp_in_dirs(preferred: LspBackend, dirs: &[PathBuf]) -> Option<LspLaunch> {
    if preferred == LspBackend::Off {
        return None;
    }
    let backends: &[LspBackend] = match preferred {
        LspBackend::Auto => &LspBackend::AUTO_ORDER,
        _ => std::slice::from_ref(&preferred),
    };

    for &backend in backends {
        let Some((binary, args)) = backend.binary_and_args() else {
            continue;
        };
        for dir in dirs {
            let candidate = dir.join(binary);
            if is_executable_file(&candidate) {
                return Some(LspLaunch {
                    backend,
                    program: candidate,
                    args: args.iter().map(|s| (*s).to_owned()).collect(),
                });
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
}

/// Completion item returned by the LSP server.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LspCompletion {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documentation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub insert_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_text: Option<String>,
}

/// Resolved go-to-definition target, mapped either to a notebook cell or an
/// external filesystem path.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LspLocation {
    Cell {
        cell_id: String,
        line: usize,
        col: usize,
    },
    External {
        path: PathBuf,
        line: usize,
        col: usize,
    },
}

/// Severity level of an LSP diagnostic.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LspSeverity {
    Error,
    Warning,
    Information,
    Hint,
}

impl LspSeverity {
    fn from_lsp(value: Option<u64>) -> Self {
        match value {
            Some(1) | None => Self::Error,
            Some(2) => Self::Warning,
            Some(3) => Self::Information,
            Some(4) => Self::Hint,
            Some(_) => Self::Information,
        }
    }
}

/// Diagnostic mapped back into a notebook cell's local coordinates.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LspDiagnostic {
    pub line: usize,
    pub col: usize,
    pub end_line: usize,
    pub end_col: usize,
    pub severity: LspSeverity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub message: String,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum DocumentSyncState {
    #[default]
    Unopened,
    Open {
        version: i32,
    },
}

impl DocumentSyncState {
    fn version(self) -> i32 {
        match self {
            Self::Unopened => 0,
            Self::Open { version } => version,
        }
    }
}

struct SharedState {
    shadow: ShadowDocument,
    document_sync: DocumentSyncState,
    diagnostics: HashMap<String, Vec<LspDiagnostic>>,
    diagnostics_version: u64,
    diagnostics_doc_version: Option<i32>,
    unverified_diagnostics: Option<HashMap<String, Vec<LspDiagnostic>>>,
    unverified_diagnostics_version: u64,
    closed: bool,
}

type PendingMap = HashMap<i64, mpsc::Sender<Result<Value>>>;

/// Stdio JSON-RPC client managing a single Python LSP subprocess for one notebook.
pub struct LspClient {
    child: Child,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    pending: Arc<Mutex<PendingMap>>,
    shared: Arc<Mutex<SharedState>>,
    diag_notify: Arc<Condvar>,
    reader: Option<JoinHandle<()>>,
    next_id: AtomicI64,
    document_uri: String,
    request_timeout: Duration,
    server_capabilities: Value,
    shutdown_done: bool,
}

impl LspClient {
    /// Spawn the LSP server described by `launch` with `root_dir` as its workspace
    /// root, and complete the `initialize` / `initialized` handshake.
    pub fn start(launch: &LspLaunch, root_dir: &Path) -> Result<Self> {
        Self::start_with_timeout(launch, root_dir, DEFAULT_REQUEST_TIMEOUT)
    }

    /// Spawn the LSP server with a custom per-request timeout.
    pub fn start_with_timeout(
        launch: &LspLaunch,
        root_dir: &Path,
        request_timeout: Duration,
    ) -> Result<Self> {
        let canonical_root = root_dir
            .canonicalize()
            .unwrap_or_else(|_| root_dir.to_path_buf());
        let root_uri = path_to_file_uri(&canonical_root);
        let shadow_path = canonical_root.join(SHADOW_FILENAME);
        let document_uri = path_to_file_uri(&shadow_path);
        let workspace_name = canonical_root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("notebook")
            .to_owned();

        let mut child = Command::new(&launch.program)
            .args(&launch.args)
            .current_dir(&canonical_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("spawn LSP server {}", launch.program.display()))?;

        let child_stdin = child
            .stdin
            .take()
            .context("LSP subprocess stdin was not piped")?;
        let child_stdout = child
            .stdout
            .take()
            .context("LSP subprocess stdout was not piped")?;

        let stdin = Arc::new(Mutex::new(Some(child_stdin)));
        let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));
        let shared = Arc::new(Mutex::new(SharedState {
            shadow: ShadowDocument::default(),
            document_sync: DocumentSyncState::Unopened,
            diagnostics: HashMap::new(),
            diagnostics_version: 0,
            diagnostics_doc_version: None,
            unverified_diagnostics: None,
            unverified_diagnostics_version: 0,
            closed: false,
        }));
        let diag_notify = Arc::new(Condvar::new());

        let reader = spawn_reader_thread(
            child_stdout,
            Arc::clone(&stdin),
            Arc::clone(&pending),
            Arc::clone(&shared),
            Arc::clone(&diag_notify),
            document_uri.clone(),
        )?;

        let mut client = Self {
            child,
            stdin,
            pending,
            shared,
            diag_notify,
            reader: Some(reader),
            next_id: AtomicI64::new(1),
            document_uri,
            request_timeout,
            server_capabilities: Value::Null,
            shutdown_done: false,
        };

        let init_params = json!({
            "processId": std::process::id(),
            "clientInfo": {
                "name": "turbobook",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "rootUri": root_uri,
            "workspaceFolders": [{
                "uri": root_uri,
                "name": workspace_name,
            }],
            "capabilities": {
                "textDocument": {
                    "synchronization": {
                        "dynamicRegistration": false,
                        "willSave": false,
                        "didSave": false,
                    },
                    "completion": {
                        "completionItem": {
                            "snippetSupport": false,
                            "documentationFormat": ["markdown", "plaintext"],
                        },
                    },
                    "hover": {
                        "contentFormat": ["markdown", "plaintext"],
                    },
                    "definition": {
                        "linkSupport": true,
                    },
                    "publishDiagnostics": {
                        "relatedInformation": false,
                    },
                },
                "workspace": {
                    "workspaceFolders": true,
                    "configuration": true,
                },
            },
        });

        let init_result = match client
            .send_request("initialize", init_params, request_timeout)
            .context("LSP initialize handshake failed")
        {
            Ok(result) => result,
            Err(err) => {
                client.force_terminate();
                return Err(err);
            }
        };
        client.server_capabilities = init_result
            .get("capabilities")
            .cloned()
            .unwrap_or(Value::Null);

        if let Err(err) = client
            .send_notification("initialized", json!({}))
            .context("send LSP initialized notification")
        {
            client.force_terminate();
            return Err(err);
        }

        Ok(client)
    }

    /// Virtual `file://` URI used for the combined shadow document.
    pub fn document_uri(&self) -> &str {
        &self.document_uri
    }

    /// Server capabilities returned during `initialize`.
    pub fn server_capabilities(&self) -> &Value {
        &self.server_capabilities
    }

    /// Snapshot of the current shadow document.
    pub fn shadow_document(&self) -> ShadowDocument {
        self.shared
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .shadow
            .clone()
    }

    /// Rebuild the combined shadow document from `cells` and synchronize it with
    /// the LSP server (`textDocument/didOpen` on first sync, then
    /// `textDocument/didChange` with a monotonically increasing version).
    pub fn sync_cells(&mut self, cells: Vec<(String, String)>) -> Result<()> {
        let shadow = ShadowDocument::new(cells);
        let text = shadow.text().to_owned();
        let (was_opened, version) = {
            let mut state = self
                .shared
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let was_opened = matches!(state.document_sync, DocumentSyncState::Open { .. });
            let version = state.document_sync.version() + 1;
            state.shadow = shadow;
            state.document_sync = DocumentSyncState::Open { version };
            // Invalidate pre-edit diagnostics immediately so slow LSP responses (>400ms)
            // never cause callers to observe stale diagnostics from a previous version.
            state.diagnostics.clear();
            state.diagnostics_doc_version = None;
            state.unverified_diagnostics = None;
            self.diag_notify.notify_all();
            (was_opened, version)
        };

        if !was_opened {
            if let Err(err) = self.send_notification(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": self.document_uri,
                        "languageId": "python",
                        "version": version,
                        "text": text,
                    }
                }),
            ) {
                let mut state = self
                    .shared
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                state.document_sync = DocumentSyncState::Unopened;
                return Err(err);
            }
        } else {
            self.send_notification(
                "textDocument/didChange",
                json!({
                    "textDocument": {
                        "uri": self.document_uri,
                        "version": version,
                    },
                    "contentChanges": [{
                        "text": text,
                    }],
                }),
            )?;
        }

        Ok(())
    }

    /// Request completions at a cell-local `(line, col)` position.
    pub fn complete(&self, cell_id: &str, line: usize, col: usize) -> Result<Vec<LspCompletion>> {
        let Some((shadow_line, shadow_col)) = self.map_cell_position(cell_id, line, col) else {
            return Ok(Vec::new());
        };
        let response = self.send_request(
            "textDocument/completion",
            json!({
                "textDocument": { "uri": self.document_uri },
                "position": { "line": shadow_line, "character": shadow_col },
            }),
            self.request_timeout,
        )?;
        Ok(parse_completions(&response))
    }

    /// Request hover documentation at a cell-local `(line, col)` position.
    pub fn hover(&self, cell_id: &str, line: usize, col: usize) -> Result<Option<String>> {
        let Some((shadow_line, shadow_col)) = self.map_cell_position(cell_id, line, col) else {
            return Ok(None);
        };
        let response = self.send_request(
            "textDocument/hover",
            json!({
                "textDocument": { "uri": self.document_uri },
                "position": { "line": shadow_line, "character": shadow_col },
            }),
            self.request_timeout,
        )?;
        Ok(parse_hover(&response))
    }

    /// Request go-to-definition at a cell-local `(line, col)` position.
    ///
    /// Locations inside the shadow document are mapped back to
    /// [`LspLocation::Cell`]; locations in other files return
    /// [`LspLocation::External`].
    pub fn definition(
        &self,
        cell_id: &str,
        line: usize,
        col: usize,
    ) -> Result<Option<LspLocation>> {
        let Some((shadow_line, shadow_col)) = self.map_cell_position(cell_id, line, col) else {
            return Ok(None);
        };
        let response = self.send_request(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": self.document_uri },
                "position": { "line": shadow_line, "character": shadow_col },
            }),
            self.request_timeout,
        )?;
        let shadow = self.shadow_document();
        Ok(parse_definition(&response, &self.document_uri, &shadow))
    }

    /// Return the latest published diagnostics grouped by `cell_id` for the current
    /// shadow document version (falling back to unverified unversioned diagnostics only when
    /// no versioned diagnostics exist for this document, or empty while pending).
    pub fn diagnostics(&self) -> HashMap<String, Vec<LspDiagnostic>> {
        let state = self
            .shared
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if matches!(
            state.document_sync,
            DocumentSyncState::Open { version } if state.diagnostics_doc_version == Some(version)
        ) {
            state.diagnostics.clone()
        } else if let Some(unverified) = &state.unverified_diagnostics {
            unverified.clone()
        } else {
            HashMap::new()
        }
    }

    /// Return the latest diagnostics ONLY once a versioned `publishDiagnostics` notification
    /// explicitly matching the current shadow document version has arrived.
    ///
    /// Distinguishes `None` (still pending or only unversioned/unverified notifications seen)
    /// from `Some(empty)` (confirmed zero errors for the current document version).
    pub fn diagnostics_for_current_version(&self) -> Option<HashMap<String, Vec<LspDiagnostic>>> {
        let state = self
            .shared
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        matches!(
            state.document_sync,
            DocumentSyncState::Open { version } if state.diagnostics_doc_version == Some(version)
        )
        .then(|| state.diagnostics.clone())
    }

    /// Return the latest unversioned `publishDiagnostics` payload tracked separately as
    /// unverified (never treated as version-confirmed for `diagnostics_for_current_version`).
    pub fn unverified_diagnostics(&self) -> Option<HashMap<String, Vec<LspDiagnostic>>> {
        self.shared
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .unverified_diagnostics
            .clone()
    }

    /// Wait until version-matched diagnostics arrive for `target_doc_version`, or return `None`
    /// if `timeout` elapses, the server closes, or the document advances past `target_doc_version`.
    ///
    /// Unversioned notifications are tracked separately as unverified and will NEVER satisfy
    /// this wait, guaranteeing a delayed pre-edit notification cannot satisfy a post-edit wait.
    pub fn wait_for_current_version_diagnostics(
        &self,
        target_doc_version: i32,
        timeout: Duration,
    ) -> Option<HashMap<String, Vec<LspDiagnostic>>> {
        match self.wait_for_current_version_diagnostics_status(target_doc_version, timeout) {
            DiagnosticsWaitResult::Ready(diagnostics) => Some(diagnostics),
            DiagnosticsWaitResult::Pending | DiagnosticsWaitResult::Closed => None,
        }
    }

    /// Whether the underlying LSP server process has exited or disconnected.
    pub fn is_closed(&self) -> bool {
        self.shutdown_done
            || self
                .shared
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .closed
    }

    /// Wait until version-matched diagnostics arrive for `target_doc_version`, distinguishing
    /// a server disconnect/exit (`DiagnosticsWaitResult::Closed`) from a timeout or newer
    /// document version (`DiagnosticsWaitResult::Pending`).
    pub fn wait_for_current_version_diagnostics_status(
        &self,
        target_doc_version: i32,
        timeout: Duration,
    ) -> DiagnosticsWaitResult {
        if self.shutdown_done {
            return DiagnosticsWaitResult::Closed;
        }
        let deadline = Instant::now() + timeout;
        let mut guard = self
            .shared
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        loop {
            let current_version = guard.document_sync.version();
            if current_version == target_doc_version
                && guard.diagnostics_doc_version == Some(target_doc_version)
            {
                return DiagnosticsWaitResult::Ready(guard.diagnostics.clone());
            }
            if guard.closed {
                return DiagnosticsWaitResult::Closed;
            }
            if current_version > target_doc_version {
                return DiagnosticsWaitResult::Pending;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return DiagnosticsWaitResult::Pending;
            };
            if remaining.is_zero() {
                return DiagnosticsWaitResult::Pending;
            }
            let (next_guard, wait_res) = self
                .diag_notify
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|poison| poison.into_inner());
            guard = next_guard;
            if wait_res.timed_out() {
                if guard.document_sync.version() == target_doc_version
                    && guard.diagnostics_doc_version == Some(target_doc_version)
                {
                    return DiagnosticsWaitResult::Ready(guard.diagnostics.clone());
                }
                if guard.closed {
                    return DiagnosticsWaitResult::Closed;
                }
                return DiagnosticsWaitResult::Pending;
            }
        }
    }

    /// Current monotonically increasing shadow document version sent to the LSP server.
    pub fn document_version(&self) -> i32 {
        self.shared
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .document_sync
            .version()
    }

    /// Monotonically increasing counter incremented each time
    /// `textDocument/publishDiagnostics` updates the shadow document's diagnostics.
    pub fn diagnostics_version(&self) -> u64 {
        self.shared
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .diagnostics_version
    }

    /// Wait until [`Self::diagnostics_version`] reaches at least `min_version`
    /// or `timeout` elapses. Returns `true` if the target version was observed.
    pub fn wait_for_diagnostics(&self, min_version: u64, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = self
            .shared
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        while guard.diagnostics_version < min_version {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (next_guard, wait_res) = self
                .diag_notify
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|poison| poison.into_inner());
            guard = next_guard;
            if wait_res.timed_out() && guard.diagnostics_version < min_version {
                return false;
            }
        }
        true
    }

    /// Perform an orderly LSP `shutdown` request followed by `exit` notification,
    /// close stdio, and terminate/reap the subprocess.
    pub fn shutdown(&mut self) -> Result<()> {
        if self.shutdown_done {
            return Ok(());
        }
        self.shutdown_done = true;

        let shutdown_result = self.send_request("shutdown", Value::Null, SHUTDOWN_TIMEOUT);
        let _ = self.send_notification("exit", Value::Null);

        if let Ok(mut guard) = self.stdin.lock() {
            guard.take();
        }

        let deadline = Instant::now() + Duration::from_millis(500);
        let mut exited = false;
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) => {
                    exited = true;
                    break;
                }
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
        if !exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }

        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }

        shutdown_result.map(|_| ())
    }

    fn force_terminate(&mut self) {
        self.shutdown_done = true;
        if let Ok(mut guard) = self.stdin.lock() {
            guard.take();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
    }

    fn map_cell_position(&self, cell_id: &str, line: usize, col: usize) -> Option<(u32, u32)> {
        let state = self
            .shared
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.shadow.cell_to_shadow(cell_id, line, col)
    }

    fn send_request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            pending.insert(id, tx);
        }

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        if let Err(err) = write_locked_message(&self.stdin, &payload) {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            pending.remove(&id);
            return Err(err).with_context(|| format!("send LSP request '{method}'"));
        }

        match rx.recv_timeout(timeout) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let mut pending = self
                    .pending
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                pending.remove(&id);
                bail!("LSP request '{method}' timed out after {timeout:?}");
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let mut pending = self
                    .pending
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                pending.remove(&id);
                bail!("LSP server disconnected while waiting for '{method}'");
            }
        }
    }

    fn send_notification(&self, method: &str, params: Value) -> Result<()> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        write_locked_message(&self.stdin, &payload)
            .with_context(|| format!("send LSP notification '{method}'"))
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn spawn_reader_thread(
    stdout: std::process::ChildStdout,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    pending: Arc<Mutex<PendingMap>>,
    shared: Arc<Mutex<SharedState>>,
    diag_notify: Arc<Condvar>,
    document_uri: String,
) -> Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("turbobook-lsp-reader".into())
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some(message)) = read_lsp_message(&mut reader) {
                let has_method = message.get("method").and_then(Value::as_str);
                let has_id = message.get("id").filter(|id| !id.is_null());

                match (has_method, has_id) {
                    // Server-to-client request: answer cleanly so the server never stalls.
                    (Some(method), Some(id)) => {
                        let reply = build_server_request_reply(method, id, message.get("params"));
                        let _ = write_locked_message(&stdin, &reply);
                    }
                    // Response to one of our pending client requests.
                    (None, Some(id)) => {
                        if let Some(req_id) = id.as_i64() {
                            let sender = {
                                let mut map =
                                    pending.lock().unwrap_or_else(|poison| poison.into_inner());
                                map.remove(&req_id)
                            };
                            if let Some(tx) = sender {
                                let outcome = if let Some(err) = message.get("error") {
                                    let code =
                                        err.get("code").and_then(Value::as_i64).unwrap_or(-32000);
                                    let msg = err
                                        .get("message")
                                        .and_then(Value::as_str)
                                        .unwrap_or("unknown LSP error");
                                    Err(anyhow!("LSP error ({code}): {msg}"))
                                } else {
                                    Ok(message.get("result").cloned().unwrap_or(Value::Null))
                                };
                                let _ = tx.send(outcome);
                            }
                        }
                    }
                    // Server notification.
                    (Some("textDocument/publishDiagnostics"), None) => {
                        if let Some(params) = message.get("params") {
                            handle_publish_diagnostics(
                                params,
                                &document_uri,
                                &shared,
                                &diag_notify,
                            );
                        }
                    }
                    _ => {}
                }
            }

            // Wake any in-flight callers if the server exited unexpectedly.
            {
                let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
                state.closed = true;
                diag_notify.notify_all();
            }
            let mut map = pending.lock().unwrap_or_else(|poison| poison.into_inner());
            for (_, tx) in map.drain() {
                let _ = tx.send(Err(anyhow!("LSP server closed stdout")));
            }
        })
        .context("spawn LSP reader thread")
}

fn build_server_request_reply(method: &str, id: &Value, params: Option<&Value>) -> Value {
    let result = if method == "workspace/configuration" {
        let count = params
            .and_then(|p| p.get("items"))
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        Value::Array(vec![Value::Null; count])
    } else {
        Value::Null
    };

    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn handle_publish_diagnostics(
    params: &Value,
    document_uri: &str,
    shared: &Arc<Mutex<SharedState>>,
    diag_notify: &Arc<Condvar>,
) {
    let Some(uri) = params.get("uri").and_then(Value::as_str) else {
        return;
    };
    if !uris_match(uri, document_uri) {
        return;
    }
    let Some(raw_list) = params.get("diagnostics").and_then(Value::as_array) else {
        return;
    };

    let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
    let current_version = state.document_sync.version();
    let notification_version = params.get("version").and_then(Value::as_i64);
    if let Some(version) = notification_version
        && version != i64::from(current_version)
    {
        return;
    }
    let mut mapped: HashMap<String, Vec<LspDiagnostic>> = HashMap::new();

    for diag in raw_list {
        let Some(range) = diag.get("range") else {
            continue;
        };
        let Some((start_line, start_char)) = parse_position(range.get("start")) else {
            continue;
        };
        let Some((cell_id, line, col)) = state.shadow.shadow_to_cell(start_line, start_char) else {
            continue;
        };

        let (end_line, end_col) = parse_position(range.get("end"))
            .and_then(|(el, ec)| state.shadow.shadow_to_cell(el, ec))
            .filter(|(end_cell, _, _)| end_cell == &cell_id)
            .map(|(_, el, ec)| (el, ec))
            .or_else(|| state.shadow.cell_end_position(&cell_id))
            .unwrap_or((line, col));

        let severity = LspSeverity::from_lsp(diag.get("severity").and_then(Value::as_u64));
        let code = diag.get("code").and_then(|c| match c {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        });
        let source = diag
            .get("source")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let message = diag
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();

        mapped.entry(cell_id).or_default().push(LspDiagnostic {
            line,
            col,
            end_line,
            end_col,
            severity,
            code,
            source,
            message,
        });
    }

    if notification_version.is_some() {
        state.diagnostics = mapped;
        state.diagnostics_doc_version = Some(current_version);
        state.unverified_diagnostics = None;
    } else {
        // Track unversioned publishDiagnostics separately as unverified; NEVER stamp
        // `diagnostics_doc_version` so delayed pre-edit notifications cannot masquerade as
        // confirmed diagnostics for a newer document version.
        state.unverified_diagnostics = Some(mapped);
        state.unverified_diagnostics_version += 1;
    }
    state.diagnostics_version += 1;
    diag_notify.notify_all();
}

fn write_locked_message(stdin: &Arc<Mutex<Option<ChildStdin>>>, payload: &Value) -> Result<()> {
    let mut guard = stdin.lock().unwrap_or_else(|poison| poison.into_inner());
    let Some(writer) = guard.as_mut() else {
        bail!("LSP stdin is closed");
    };
    write_lsp_message(writer, payload)
}

fn write_lsp_message(writer: &mut impl Write, payload: &Value) -> Result<()> {
    let body = serde_json::to_vec(payload)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()?;
    Ok(())
}

fn read_lsp_message(reader: &mut impl BufRead) -> Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut saw_header = false;
    let mut line = String::new();

    loop {
        line.clear();
        let bytes = reader.read_line(&mut line)?;
        if bytes == 0 {
            if !saw_header {
                return Ok(None);
            }
            bail!("unexpected EOF while reading LSP headers");
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if saw_header {
                break;
            }
            continue;
        }
        saw_header = true;
        if let Some((name, value)) = trimmed.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            let len: usize = value
                .trim()
                .parse()
                .context("invalid LSP Content-Length header")?;
            content_length = Some(len);
        }
    }

    let length = content_length.context("missing LSP Content-Length header")?;
    if length > MAX_LSP_MESSAGE_BYTES {
        bail!("LSP message exceeds maximum size ({length} bytes)");
    }

    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;
    let value: Value = serde_json::from_slice(&body).context("parse LSP JSON-RPC body")?;
    Ok(Some(value))
}

fn parse_position(value: Option<&Value>) -> Option<(u32, u32)> {
    let obj = value?;
    let line = u32::try_from(obj.get("line")?.as_u64()?).ok()?;
    let character = u32::try_from(obj.get("character")?.as_u64()?).ok()?;
    Some((line, character))
}

fn parse_completions(result: &Value) -> Vec<LspCompletion> {
    let items = if let Some(arr) = result.as_array() {
        arr
    } else if let Some(arr) = result.get("items").and_then(Value::as_array) {
        arr
    } else {
        return Vec::new();
    };

    items
        .iter()
        .filter_map(|item| {
            let label = item.get("label")?.as_str()?.to_owned();
            let kind = item
                .get("kind")
                .and_then(Value::as_u64)
                .map(completion_kind_name)
                .map(str::to_owned);
            let detail = item
                .get("detail")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let documentation = item.get("documentation").and_then(extract_markup_or_string);
            let insert_text = item
                .get("insertText")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let sort_text = item
                .get("sortText")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Some(LspCompletion {
                label,
                kind,
                detail,
                documentation,
                insert_text,
                sort_text,
            })
        })
        .collect()
}

fn completion_kind_name(kind: u64) -> &'static str {
    match kind {
        1 => "text",
        2 => "method",
        3 => "function",
        4 => "constructor",
        5 => "field",
        6 => "variable",
        7 => "class",
        8 => "interface",
        9 => "module",
        10 => "property",
        11 => "unit",
        12 => "value",
        13 => "enum",
        14 => "keyword",
        15 => "snippet",
        16 => "color",
        17 => "file",
        18 => "reference",
        19 => "folder",
        20 => "enum_member",
        21 => "constant",
        22 => "struct",
        23 => "event",
        24 => "operator",
        25 => "type_parameter",
        _ => "other",
    }
}

fn extract_markup_or_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Object(map) => {
            let text = map.get("value").and_then(Value::as_str)?;
            if let Some(lang) = map.get("language").and_then(Value::as_str) {
                Some(format!("```{lang}\n{text}\n```"))
            } else {
                Some(text.to_owned())
            }
        }
        _ => None,
    }
}

fn parse_hover(result: &Value) -> Option<String> {
    let contents = result.get("contents")?;
    let text = match contents {
        Value::String(s) => s.clone(),
        Value::Object(_) => extract_markup_or_string(contents)?,
        Value::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .filter_map(extract_markup_or_string)
                .filter(|s| !s.trim().is_empty())
                .collect();
            parts.join("\n\n")
        }
        _ => return None,
    };
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

fn parse_definition(
    result: &Value,
    document_uri: &str,
    shadow: &ShadowDocument,
) -> Option<LspLocation> {
    if result.is_null() {
        return None;
    }
    let candidates: Vec<&Value> = if let Some(arr) = result.as_array() {
        arr.iter().collect()
    } else if result.is_object() {
        vec![result]
    } else {
        return None;
    };

    for item in candidates {
        // Support both `Location` ({ uri, range }) and `LocationLink` ({ targetUri, targetSelectionRange/targetRange }).
        let (uri, range) = if let Some(uri) = item.get("uri").and_then(Value::as_str) {
            (uri, item.get("range"))
        } else if let Some(uri) = item.get("targetUri").and_then(Value::as_str) {
            (
                uri,
                item.get("targetSelectionRange")
                    .or_else(|| item.get("targetRange")),
            )
        } else {
            continue;
        };

        let Some((line, character)) = parse_position(range.and_then(|r| r.get("start"))) else {
            continue;
        };

        if uris_match(uri, document_uri) {
            if let Some((cell_id, local_line, local_col)) = shadow.shadow_to_cell(line, character) {
                return Some(LspLocation::Cell {
                    cell_id,
                    line: local_line,
                    col: local_col,
                });
            }
            continue;
        }

        if let Some(path) = file_uri_to_path(uri) {
            return Some(LspLocation::External {
                path,
                line: line as usize,
                col: character as usize,
            });
        }
    }

    None
}

/// Convert an absolute filesystem path into a `file://` URI with RFC 3986 percent-encoding.
pub fn path_to_file_uri(path: &Path) -> String {
    let raw = path.as_os_str().as_encoded_bytes();
    let mut uri = String::from("file://");
    if !raw.starts_with(b"/") {
        uri.push('/');
    }
    for &byte in raw {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~') {
            uri.push(byte as char);
        } else {
            uri.push('%');
            uri.push(hex_upper(byte >> 4));
            uri.push(hex_upper(byte & 0x0f));
        }
    }
    uri
}

/// Decode a `file://` URI back into a local [`PathBuf`].
pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri
        .strip_prefix("file://localhost")
        .or_else(|| uri.strip_prefix("file://"))?;
    if !rest.starts_with('/') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2]))
        {
            decoded.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    Some(PathBuf::from(std::ffi::OsString::from_vec(decoded)))
}

fn uris_match(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match (file_uri_to_path(a), file_uri_to_path(b)) {
        (Some(pa), Some(pb)) => {
            pa == pb
                || pa
                    .canonicalize()
                    .ok()
                    .zip(pb.canonicalize().ok())
                    .is_some_and(|(ca, cb)| ca == cb)
        }
        _ => false,
    }
}

fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'A' + (nibble - 10)) as char,
        _ => '0',
    }
}

fn from_hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn shadow_document_bidirectional_mapping_across_multiline_cells_and_edits() {
        let cells = vec![
            (
                "cell-a".into(),
                "import math\n\ndef area(r: float) -> float:\n    return math.pi * r * r".into(),
            ),
            ("cell-empty".into(), "".into()),
            ("cell-b".into(), "val = area(3.0)\n".into()),
            ("cell-unicode".into(), "msg = '🚀 hi'\nprint(msg)".into()),
        ];

        let doc = ShadowDocument::new(cells);
        assert_eq!(doc.cell_count(), 4);
        assert!(doc.text().contains("# %% cell:cell-a\nimport math\n"));
        assert!(doc.text().contains("# %% cell:cell-empty\n\n"));
        assert!(doc.text().contains("# %% cell:cell-b\nval = area(3.0)\n\n"));

        // Verify delimiter lines return None.
        for span in doc.spans() {
            assert_eq!(doc.shadow_to_cell(span.delimiter_line, 0), None);
        }

        // Verify every line of every cell round-trips cleanly.
        assert_eq!(doc.cell_to_shadow("cell-a", 0, 7), Some((1, 7)));
        assert_eq!(doc.shadow_to_cell(1, 7), Some(("cell-a".into(), 0, 7)));

        assert_eq!(doc.cell_to_shadow("cell-a", 3, 11), Some((4, 11)));
        assert_eq!(doc.shadow_to_cell(4, 11), Some(("cell-a".into(), 3, 11)));
        assert_eq!(doc.cell_to_shadow("cell-a", 4, 0), None);

        // Empty cell occupies exactly 1 editable line after its delimiter.
        let (empty_line, empty_col) = doc.cell_to_shadow("cell-empty", 0, 0).unwrap();
        assert_eq!(empty_line, 6);
        assert_eq!(empty_col, 0);
        assert_eq!(
            doc.shadow_to_cell(empty_line, empty_col),
            Some(("cell-empty".into(), 0, 0))
        );

        // Trailing newline in cell-b produces 2 logical lines (0 and 1).
        let (b0_line, _) = doc.cell_to_shadow("cell-b", 0, 4).unwrap();
        let (b1_line, _) = doc.cell_to_shadow("cell-b", 1, 0).unwrap();
        assert_eq!(b1_line, b0_line + 1);
        assert_eq!(
            doc.shadow_to_cell(b0_line, 4),
            Some(("cell-b".into(), 0, 4))
        );
        assert_eq!(
            doc.shadow_to_cell(b1_line, 0),
            Some(("cell-b".into(), 1, 0))
        );

        // Astral Unicode ('🚀') converts char col <-> UTF-16 code units accurately.
        // Line 0 of cell-unicode: "msg = '🚀 hi'"
        // char index 7 is '🚀' (2 UTF-16 code units), char index 8 is ' ' (UTF-16 col 9).
        let (u_line, u_col_after_emoji) = doc.cell_to_shadow("cell-unicode", 0, 8).unwrap();
        assert_eq!(u_col_after_emoji, 9);
        assert_eq!(
            doc.shadow_to_cell(u_line, u_col_after_emoji),
            Some(("cell-unicode".into(), 0, 8))
        );

        // Simulate editing cell-a (adding 2 lines) and rebuilding: offsets shift cleanly.
        let edited = ShadowDocument::from_cells([
            ("cell-a", "import math\nx = 1\ny = 2\nreturn x + y"),
            ("cell-b", "z = x + y"),
        ]);
        let (edited_b_line, edited_b_col) = edited.cell_to_shadow("cell-b", 0, 4).unwrap();
        assert_eq!(edited_b_line, 6);
        assert_eq!(edited_b_col, 4);
        assert_eq!(
            edited.shadow_to_cell(edited_b_line, edited_b_col),
            Some(("cell-b".into(), 0, 4))
        );
        assert_eq!(edited.shadow_to_cell(999, 0), None);
        assert_eq!(edited.cell_to_shadow("missing", 0, 0), None);
    }

    #[test]
    fn shadow_document_handles_many_cells_and_crlf() {
        let cells: Vec<(String, String)> = (0..200)
            .map(|i| (format!("c{i}"), format!("v{i} = {i}\r\nprint(v{i})")))
            .collect();
        let doc = ShadowDocument::new(cells);
        for i in [0usize, 1, 73, 199] {
            let id = format!("c{i}");
            let (sline, scol) = doc.cell_to_shadow(&id, 1, 6).unwrap();
            assert_eq!(doc.shadow_to_cell(sline, scol), Some((id, 1, 6)));
        }
    }

    #[test]
    fn discover_lsp_respects_priority_order_and_venv_preference() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let venv_bin = tmp.path().join("venv").join("bin");
        let sys_bin = tmp.path().join("sys").join("bin");
        fs::create_dir_all(&venv_bin)?;
        fs::create_dir_all(&sys_bin)?;

        let make_exec = |path: &Path| -> Result<()> {
            fs::write(path, "#!/bin/sh\nexit 0\n")?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
            Ok(())
        };

        // Non-executable file should be ignored.
        fs::write(venv_bin.join("ty"), "not executable")?;
        make_exec(&sys_bin.join("pylsp"))?;
        make_exec(&sys_bin.join("pyright-langserver"))?;

        let dirs = vec![venv_bin.clone(), sys_bin.clone()];

        // pyright beats pylsp when ty/basedpyright are absent or non-executable.
        let found = discover_lsp_in_dirs(LspBackend::Auto, &dirs).unwrap();
        assert_eq!(found.backend, LspBackend::Pyright);
        assert_eq!(found.program, sys_bin.join("pyright-langserver"));
        assert_eq!(found.args, vec!["--stdio"]);

        // Adding basedpyright beats pyright.
        make_exec(&sys_bin.join("basedpyright-langserver"))?;
        let found = discover_lsp_in_dirs(LspBackend::Auto, &dirs).unwrap();
        assert_eq!(found.backend, LspBackend::BasedPyright);
        assert_eq!(found.args, vec!["--stdio"]);

        // Adding executable ty in both sys_bin and venv_bin picks ty from venv_bin first.
        make_exec(&sys_bin.join("ty"))?;
        make_exec(&venv_bin.join("ty"))?;
        let found = discover_lsp_in_dirs(LspBackend::Auto, &dirs).unwrap();
        assert_eq!(found.backend, LspBackend::Ty);
        assert_eq!(found.program, venv_bin.join("ty"));
        assert_eq!(found.args, vec!["server"]);

        // Explicit backend selection and Off work.
        let pylsp = discover_lsp_in_dirs(LspBackend::Pylsp, &dirs).unwrap();
        assert_eq!(pylsp.backend, LspBackend::Pylsp);
        assert!(pylsp.args.is_empty());
        assert_eq!(discover_lsp_in_dirs(LspBackend::Off, &dirs), None);

        Ok(())
    }

    #[test]
    fn uri_round_trip_handles_spaces_and_special_chars() {
        let path = PathBuf::from("/tmp/my notebook/café #1/test.py");
        let uri = path_to_file_uri(&path);
        assert!(uri.starts_with("file:///tmp/my%20notebook/"));
        assert_eq!(file_uri_to_path(&uri), Some(path));
    }

    #[test]
    fn mock_stdio_lsp_full_round_trip() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let script_path = tmp.path().join("mock_lsp.py");
        let external_target = tmp.path().join("helper_lib.py");
        fs::write(&external_target, "def helper_fn():\n    return 42\n")?;
        let external_target = external_target.canonicalize()?;
        let external_uri = path_to_file_uri(&external_target);

        let mock_server = r#"
import json
import sys

def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        stripped = line.decode("ascii", errors="replace").strip()
        if not stripped:
            if headers:
                break
            continue
        if ":" in stripped:
            k, v = stripped.split(":", 1)
            headers[k.strip().lower()] = v.strip()
    length = int(headers.get("content-length", "0"))
    body = sys.stdin.buffer.read(length)
    if len(body) < length:
        return None
    return json.loads(body.decode("utf-8"))

def send_msg(obj):
    data = json.dumps(obj).encode("utf-8")
    header = f"Content-Length: {len(data)}\r\n\r\n".encode("ascii")
    sys.stdout.buffer.write(header + data)
    sys.stdout.buffer.flush()

doc_text = ""
doc_uri = ""
external_uri = sys.argv[1]
got_shutdown = False

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        send_msg({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "capabilities": {
                    "textDocumentSync": 1,
                    "completionProvider": {"triggerCharacters": ["."]},
                    "hoverProvider": True,
                    "definitionProvider": True,
                }
            },
        })
    elif method == "initialized":
        # Exercise server-to-client request handling too.
        send_msg({
            "jsonrpc": "2.0",
            "id": 999,
            "method": "workspace/configuration",
            "params": {"items": [{"section": "python"}]},
        })
    elif method in ("textDocument/didOpen", "textDocument/didChange"):
        if method == "textDocument/didOpen":
            td = params["textDocument"]
            doc_uri = td["uri"]
            doc_text = td["text"]
        else:
            doc_uri = params["textDocument"]["uri"]
            doc_text = params["contentChanges"][-1]["text"]

        diags = []
        for idx, line in enumerate(doc_text.split("\n")):
            col = line.find("undefined_var")
            if col != -1:
                diags.append({
                    "range": {
                        "start": {"line": idx, "character": col},
                        "end": {"line": idx, "character": col + len("undefined_var")},
                    },
                    "severity": 1,
                    "code": "unresolved-reference",
                    "source": "mock-ty",
                    "message": "Name 'undefined_var' is not defined",
                })
        send_msg({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {"uri": doc_uri, "diagnostics": diags},
        })
    elif method == "textDocument/completion":
        send_msg({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "isIncomplete": False,
                "items": [
                    {
                        "label": "compute_total",
                        "kind": 3,
                        "detail": "(x: int) -> int",
                        "documentation": {"kind": "markdown", "value": "Compute running total."},
                        "insertText": "compute_total",
                    },
                    {
                        "label": "count",
                        "kind": 6,
                        "detail": "int",
                    },
                ],
            },
        })
    elif method == "textDocument/hover":
        send_msg({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "contents": {
                    "kind": "markdown",
                    "value": "```python\ndef compute_total(x: int) -> int\n```",
                }
            },
        })
    elif method == "textDocument/definition":
        pos = params["position"]
        lines = doc_text.split("\n")
        line_text = lines[pos["line"]] if pos["line"] < len(lines) else ""
        if "helper_fn" in line_text:
            send_msg({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "uri": external_uri,
                    "range": {
                        "start": {"line": 0, "character": 4},
                        "end": {"line": 0, "character": 13},
                    },
                },
            })
        else:
            # Jump to `def compute_total` in the shadow doc.
            target_line = 0
            for idx, line in enumerate(lines):
                if line.startswith("def compute_total"):
                    target_line = idx
                    break
            send_msg({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": [{
                    "uri": doc_uri,
                    "range": {
                        "start": {"line": target_line, "character": 4},
                        "end": {"line": target_line, "character": 17},
                    },
                }],
            })
    elif method == "shutdown":
        got_shutdown = True
        send_msg({"jsonrpc": "2.0", "id": req_id, "result": None})
    elif method == "exit":
        sys.exit(0 if got_shutdown else 1)
"#;
        fs::write(&script_path, mock_server)?;

        let launch = LspLaunch::new(
            LspBackend::Ty,
            "python3",
            ["-u", script_path.to_str().unwrap(), external_uri.as_str()],
        );

        let mut client =
            LspClient::start_with_timeout(&launch, tmp.path(), Duration::from_secs(5))?;
        assert_eq!(client.server_capabilities()["hoverProvider"], json!(true));

        // 1. didOpen + publishDiagnostics
        client.sync_cells(vec![
            (
                "cell-1".into(),
                "def compute_total(x: int) -> int:\n    return x + 1".into(),
            ),
            (
                "cell-2".into(),
                "res = compute_total(1)\nerr = undefined_var\next = helper_fn()".into(),
            ),
        ])?;

        assert!(
            client.wait_for_diagnostics(1, Duration::from_secs(5)),
            "timed out waiting for initial publishDiagnostics"
        );
        let diags = client.diagnostics();
        assert!(!diags.contains_key("cell-1"));
        let cell2_diags = diags.get("cell-2").expect("cell-2 should have diagnostic");
        assert_eq!(cell2_diags.len(), 1);
        assert_eq!(cell2_diags[0].line, 1);
        assert_eq!(cell2_diags[0].col, 6);
        assert_eq!(cell2_diags[0].end_col, 19);
        assert_eq!(cell2_diags[0].severity, LspSeverity::Error);
        assert_eq!(cell2_diags[0].source.as_deref(), Some("mock-ty"));
        assert_eq!(
            cell2_diags[0].message,
            "Name 'undefined_var' is not defined"
        );

        // 2. completion
        let items = client.complete("cell-2", 0, 10)?;
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].label, "compute_total");
        assert_eq!(items[0].kind.as_deref(), Some("function"));
        assert_eq!(items[0].detail.as_deref(), Some("(x: int) -> int"));
        assert_eq!(
            items[0].documentation.as_deref(),
            Some("Compute running total.")
        );
        assert_eq!(items[1].label, "count");
        assert_eq!(items[1].kind.as_deref(), Some("variable"));

        // 3. hover
        let hover = client.hover("cell-2", 0, 8)?;
        assert_eq!(
            hover.as_deref(),
            Some("```python\ndef compute_total(x: int) -> int\n```")
        );

        // 4. definition inside shadow document -> maps back to cell-1
        let def_internal = client.definition("cell-2", 0, 8)?;
        assert_eq!(
            def_internal,
            Some(LspLocation::Cell {
                cell_id: "cell-1".into(),
                line: 0,
                col: 4,
            })
        );

        // 5. definition outside shadow document -> maps to External PathBuf
        let def_external = client.definition("cell-2", 2, 8)?;
        assert_eq!(
            def_external,
            Some(LspLocation::External {
                path: external_target,
                line: 0,
                col: 4,
            })
        );

        // 6. didChange clears diagnostics when error is fixed
        let prev_ver = client.diagnostics_version();
        client.sync_cells(vec![
            (
                "cell-1".into(),
                "def compute_total(x: int) -> int:\n    return x + 1".into(),
            ),
            ("cell-2".into(), "res = compute_total(1)\nok = 2".into()),
        ])?;
        assert!(
            client.wait_for_diagnostics(prev_ver + 1, Duration::from_secs(5)),
            "timed out waiting for updated publishDiagnostics"
        );
        assert!(client.diagnostics().is_empty());

        // 7. clean shutdown
        client.shutdown()?;
        Ok(())
    }

    #[test]
    fn lsp_client_drop_performs_clean_shutdown_and_exit() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let script_path = tmp.path().join("mock_drop_lsp.py");
        let marker_path = tmp.path().join("shutdown_marker.txt");

        let script = r#"
import json
import sys

marker = sys.argv[1]
got_shutdown = False

def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode("ascii", errors="replace").strip()
        if not s:
            if headers:
                break
            continue
        if ":" in s:
            k, v = s.split(":", 1)
            headers[k.strip().lower()] = v.strip()
    n = int(headers.get("content-length", "0"))
    body = sys.stdin.buffer.read(n)
    return json.loads(body.decode("utf-8")) if len(body) == n else None

def send_msg(obj):
    data = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(data)}\r\n\r\n".encode("ascii") + data)
    sys.stdout.buffer.flush()

while True:
    msg = read_msg()
    if msg is None:
        break
    m = msg.get("method")
    if m == "initialize":
        send_msg({"jsonrpc": "2.0", "id": msg["id"], "result": {"capabilities": {}}})
    elif m == "shutdown":
        got_shutdown = True
        send_msg({"jsonrpc": "2.0", "id": msg["id"], "result": None})
    elif m == "exit":
        if got_shutdown:
            with open(marker, "w") as f:
                f.write("clean-exit")
        sys.exit(0)
"#;
        fs::write(&script_path, script)?;

        let launch = LspLaunch::new(
            LspBackend::Pylsp,
            "python3",
            [
                "-u",
                script_path.to_str().unwrap(),
                marker_path.to_str().unwrap(),
            ],
        );

        {
            let _client =
                LspClient::start_with_timeout(&launch, tmp.path(), Duration::from_secs(5))?;
            // Drop without calling shutdown() explicitly.
        }

        assert_eq!(fs::read_to_string(&marker_path)?, "clean-exit");
        Ok(())
    }

    #[test]
    fn parses_location_link_and_marked_string_array_hover() {
        let shadow = ShadowDocument::from_cells([("c1", "def foo():\n    pass")]);
        let doc_uri = "file:///work/__turbobook_shadow__.py";

        let link = json!([{
            "targetUri": doc_uri,
            "targetRange": {
                "start": {"line": 1, "character": 0},
                "end": {"line": 2, "character": 8}
            },
            "targetSelectionRange": {
                "start": {"line": 1, "character": 4},
                "end": {"line": 1, "character": 7}
            }
        }]);
        assert_eq!(
            parse_definition(&link, doc_uri, &shadow),
            Some(LspLocation::Cell {
                cell_id: "c1".into(),
                line: 0,
                col: 4,
            })
        );

        let hover = json!({
            "contents": [
                {"language": "python", "value": "def foo() -> None"},
                "Helper function."
            ]
        });
        assert_eq!(
            parse_hover(&hover).as_deref(),
            Some("```python\ndef foo() -> None\n```\n\nHelper function.")
        );
    }

    #[test]
    fn publish_diagnostics_keeps_unversioned_separate_from_version_matched() {
        let doc_uri = "file:///work/__turbobook_shadow__.py";
        let shared = Arc::new(Mutex::new(SharedState {
            shadow: ShadowDocument::from_cells([("c1", "x = 1"), ("c2", "y = bad")]),
            document_sync: DocumentSyncState::Open { version: 2 },
            diagnostics: HashMap::new(),
            diagnostics_version: 0,
            diagnostics_doc_version: None,
            unverified_diagnostics: None,
            unverified_diagnostics_version: 0,
            closed: false,
        }));
        let notify = Arc::new(Condvar::new());
        let make_params = |version: Option<i64>, msg: &str| {
            let mut obj = json!({
                "uri": doc_uri,
                "diagnostics": [{
                    "range": {
                        "start": {"line": 3, "character": 4},
                        "end": {"line": 3, "character": 7}
                    },
                    "severity": 1,
                    "message": msg
                }]
            });
            if let Some(v) = version {
                obj["version"] = json!(v);
            }
            obj
        };

        // Stale version 1 must be ignored.
        handle_publish_diagnostics(&make_params(Some(1), "stale"), doc_uri, &shared, &notify);
        {
            let guard = shared.lock().unwrap();
            assert_eq!(guard.diagnostics_version, 0);
            assert!(guard.diagnostics.is_empty());
            assert_eq!(guard.diagnostics_doc_version, None);
            assert!(guard.unverified_diagnostics.is_none());
        }

        // Future/mismatched version 3 must also be ignored.
        handle_publish_diagnostics(&make_params(Some(3), "future"), doc_uri, &shared, &notify);
        {
            let guard = shared.lock().unwrap();
            assert_eq!(guard.diagnostics_version, 0);
            assert!(guard.diagnostics.is_empty());
            assert_eq!(guard.diagnostics_doc_version, None);
            assert!(guard.unverified_diagnostics.is_none());
        }

        // Unversioned notification on document_version=2 is tracked ONLY as unverified
        // and MUST NOT stamp `diagnostics_doc_version = Some(2)`.
        handle_publish_diagnostics(&make_params(None, "delayed-v1"), doc_uri, &shared, &notify);
        {
            let guard = shared.lock().unwrap();
            assert_eq!(guard.diagnostics_version, 1);
            assert_eq!(guard.diagnostics_doc_version, None);
            assert!(guard.diagnostics.is_empty());
            assert_eq!(
                guard.unverified_diagnostics.as_ref().unwrap()["c2"][0].message,
                "delayed-v1"
            );
        }

        // Matching version 2 is accepted and clears unverified fallback.
        handle_publish_diagnostics(&make_params(Some(2), "current"), doc_uri, &shared, &notify);
        {
            let guard = shared.lock().unwrap();
            assert_eq!(guard.diagnostics_version, 2);
            assert_eq!(guard.diagnostics_doc_version, Some(2));
            assert_eq!(guard.diagnostics["c2"][0].message, "current");
            assert!(guard.unverified_diagnostics.is_none());
        }

        // A subsequent unversioned notification must NOT overwrite confirmed version-2 diagnostics.
        handle_publish_diagnostics(
            &make_params(None, "late-unversioned"),
            doc_uri,
            &shared,
            &notify,
        );
        {
            let guard = shared.lock().unwrap();
            assert_eq!(guard.diagnostics_doc_version, Some(2));
            assert_eq!(guard.diagnostics["c2"][0].message, "current");
            assert_eq!(
                guard.unverified_diagnostics.as_ref().unwrap()["c2"][0].message,
                "late-unversioned"
            );
        }
    }

    #[test]
    fn v1_to_v2_edit_rejects_delayed_unversioned_notification_until_versioned_v2_arrives()
    -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let script_path = tmp.path().join("delayed_unversioned_lsp.py");
        let mock_server = r#"
import json
import sys
import time

def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        stripped = line.decode("ascii", errors="replace").strip()
        if not stripped:
            if headers:
                break
            continue
        if ":" in stripped:
            k, v = stripped.split(":", 1)
            headers[k.strip().lower()] = v.strip()
    length = int(headers.get("content-length", "0"))
    body = sys.stdin.buffer.read(length)
    return json.loads(body.decode("utf-8")) if len(body) == length else None

def send_msg(obj):
    data = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(data)}\r\n\r\n".encode("ascii") + data)
    sys.stdout.buffer.flush()

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        send_msg({"jsonrpc": "2.0", "id": req_id, "result": {"capabilities": {"textDocumentSync": 1}}})
    elif method == "textDocument/didOpen":
        # Hold v1 diagnostics until didChange arrives to simulate delayed unversioned delivery.
        pass
    elif method == "textDocument/didChange":
        td = params["textDocument"]
        # 1. Deliver delayed UNVERSIONED v1 error first.
        send_msg({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": td["uri"],
                "diagnostics": [{
                    "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 3}},
                    "severity": 1,
                    "message": "delayed v1 unversioned error",
                }],
            },
        })
        # 2. Then after a delay, deliver authoritative VERSIONED v2 empty diagnostics.
        time.sleep(0.25)
        send_msg({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": td["uri"],
                "version": td["version"],
                "diagnostics": [],
            },
        })
    elif method == "shutdown":
        send_msg({"jsonrpc": "2.0", "id": req_id, "result": None})
    elif method == "exit":
        sys.exit(0)
"#;
        fs::write(&script_path, mock_server)?;
        let launch = LspLaunch::new(
            LspBackend::Ty,
            "python3",
            ["-u", script_path.to_str().unwrap()],
        );
        let mut client =
            LspClient::start_with_timeout(&launch, tmp.path(), Duration::from_secs(5))?;

        // v1 (broken) -> v2 (fixed)
        client.sync_cells(vec![("c1".into(), "bad".into())])?;
        assert_eq!(client.document_version(), 1);
        client.sync_cells(vec![("c1".into(), "x = 1".into())])?;
        assert_eq!(client.document_version(), 2);

        // Wait for the delayed unversioned notification to arrive.
        assert!(client.wait_for_diagnostics(1, Duration::from_secs(2)));
        assert!(
            client.unverified_diagnostics().is_some(),
            "delayed unversioned diagnostics should be tracked separately as unverified"
        );
        // MUST NOT be treated as confirmed v2 diagnostics!
        assert_eq!(client.diagnostics_for_current_version(), None);
        assert_eq!(
            client.wait_for_current_version_diagnostics(2, Duration::from_millis(60)),
            None
        );

        // Once the versioned v2 notification arrives, wait_for_current_version_diagnostics
        // returns Some(empty), clearly distinguishing confirmed zero errors from pending None.
        assert_eq!(
            client.wait_for_current_version_diagnostics(2, Duration::from_secs(5)),
            Some(HashMap::new())
        );
        assert_eq!(
            client.diagnostics_for_current_version(),
            Some(HashMap::new())
        );

        client.shutdown()?;
        Ok(())
    }

    #[test]
    fn sync_cells_invalidates_stale_diagnostics_during_slow_lsp_response() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let script_path = tmp.path().join("slow_lsp.py");
        let mock_server = r#"
import json
import sys
import time

def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        stripped = line.decode("ascii", errors="replace").strip()
        if not stripped:
            if headers:
                break
            continue
        if ":" in stripped:
            k, v = stripped.split(":", 1)
            headers[k.strip().lower()] = v.strip()
    length = int(headers.get("content-length", "0"))
    body = sys.stdin.buffer.read(length)
    return json.loads(body.decode("utf-8")) if len(body) == length else None

def send_msg(obj):
    data = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(data)}\r\n\r\n".encode("ascii") + data)
    sys.stdout.buffer.flush()

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        send_msg({"jsonrpc": "2.0", "id": req_id, "result": {"capabilities": {"textDocumentSync": 1}}})
    elif method == "textDocument/didOpen":
        td = params["textDocument"]
        send_msg({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": td["uri"],
                "version": td["version"],
                "diagnostics": [{
                    "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 3}},
                    "severity": 1,
                    "message": "stale v1 error",
                }],
            },
        })
    elif method == "textDocument/didChange":
        td = params["textDocument"]
        # Simulate slow analysis exceeding desktop's 400ms wait window.
        time.sleep(0.55)
        send_msg({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": td["uri"],
                "version": td["version"],
                "diagnostics": [],
            },
        })
    elif method == "shutdown":
        send_msg({"jsonrpc": "2.0", "id": req_id, "result": None})
    elif method == "exit":
        sys.exit(0)
"#;
        fs::write(&script_path, mock_server)?;
        let launch = LspLaunch::new(
            LspBackend::Ty,
            "python3",
            ["-u", script_path.to_str().unwrap()],
        );
        let mut client =
            LspClient::start_with_timeout(&launch, tmp.path(), Duration::from_secs(5))?;

        client.sync_cells(vec![("c1".into(), "bad".into())])?;
        assert!(client.wait_for_diagnostics(1, Duration::from_secs(5)));
        assert_eq!(client.diagnostics()["c1"][0].message, "stale v1 error");
        assert!(client.diagnostics_for_current_version().is_some());

        // Edit fixes the error; wait_for_diagnostics times out after 100ms before slow LSP replies.
        let prev_ver = client.diagnostics_version();
        client.sync_cells(vec![("c1".into(), "x = 1".into())])?;
        assert!(!client.wait_for_diagnostics(prev_ver + 1, Duration::from_millis(100)));
        assert!(
            client.diagnostics().is_empty(),
            "stale pre-edit diagnostics must not be returned after sync_cells"
        );
        assert!(client.diagnostics_for_current_version().is_none());

        // Once the slow LSP finishes analyzing version 2, fresh diagnostics are available.
        assert!(client.wait_for_diagnostics(prev_ver + 1, Duration::from_secs(5)));
        assert_eq!(
            client.diagnostics_for_current_version(),
            Some(HashMap::new())
        );

        client.shutdown()?;
        Ok(())
    }

    #[test]
    fn wait_for_current_version_diagnostics_status_distinguishes_closed_pending_and_ready()
    -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let script_path = tmp.path().join("exit_lsp.py");
        let mock_server = r#"
import json
import sys
import time

def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        stripped = line.decode("ascii", errors="replace").strip()
        if not stripped:
            if headers:
                break
            continue
        if ":" in stripped:
            k, v = stripped.split(":", 1)
            headers[k.strip().lower()] = v.strip()
    length = int(headers.get("content-length", "0"))
    body = sys.stdin.buffer.read(length)
    return json.loads(body.decode("utf-8")) if len(body) == length else None

def send_msg(obj):
    data = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(data)}\r\n\r\n".encode("ascii") + data)
    sys.stdout.buffer.flush()

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        send_msg({"jsonrpc": "2.0", "id": req_id, "result": {"capabilities": {"textDocumentSync": 1}}})
    elif method == "textDocument/didOpen":
        td = params["textDocument"]
        send_msg({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": td["uri"],
                "version": td["version"],
                "diagnostics": [],
            },
        })
    elif method == "textDocument/didChange":
        td = params["textDocument"]
        if td["version"] == 2:
            # Stay silent so a short wait returns Pending while server is alive.
            pass
        elif td["version"] == 3:
            # Crash/exit shortly after receiving v3 so wait wakes immediately with Closed.
            time.sleep(0.05)
            sys.exit(0)
"#;
        fs::write(&script_path, mock_server)?;
        let launch = LspLaunch::new(
            LspBackend::Ty,
            "python3",
            ["-u", script_path.to_str().unwrap()],
        );
        let mut client =
            LspClient::start_with_timeout(&launch, tmp.path(), Duration::from_secs(5))?;
        assert!(!client.is_closed());

        // v1 publishes versioned empty diagnostics -> Ready.
        client.sync_cells(vec![("c1".into(), "x = 1".into())])?;
        assert_eq!(
            client.wait_for_current_version_diagnostics_status(1, Duration::from_secs(5)),
            DiagnosticsWaitResult::Ready(HashMap::new())
        );
        assert!(!client.is_closed());

        // v2 stays silent while alive -> Pending.
        client.sync_cells(vec![("c1".into(), "x = 2".into())])?;
        assert_eq!(
            client.wait_for_current_version_diagnostics_status(2, Duration::from_millis(60)),
            DiagnosticsWaitResult::Pending
        );
        assert!(!client.is_closed());

        // v3 exits server mid-wait -> wakes immediately with Closed (not waiting full 5s!).
        client.sync_cells(vec![("c1".into(), "x = 3".into())])?;
        let started = Instant::now();
        assert_eq!(
            client.wait_for_current_version_diagnostics_status(3, Duration::from_secs(5)),
            DiagnosticsWaitResult::Closed
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "Closed wait should wake promptly on server exit, took {:?}",
            started.elapsed()
        );
        assert!(client.is_closed());

        // Subsequent waits return Closed immediately without blocking.
        let instant_start = Instant::now();
        assert_eq!(
            client.wait_for_current_version_diagnostics_status(3, Duration::from_secs(5)),
            DiagnosticsWaitResult::Closed
        );
        assert!(instant_start.elapsed() < Duration::from_millis(100));
        assert_eq!(
            client.wait_for_current_version_diagnostics(3, Duration::from_secs(5)),
            None
        );

        let _ = client.shutdown();
        Ok(())
    }
}
