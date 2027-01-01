use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    hash::{Hash as _, Hasher as _},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use gpui_kit::{
    AnyElement, App, AppContext as _, Context, ElementId, FontWeight, InteractiveElement as _,
    IntoElement, MouseButton, ParentElement as _, SharedString, StatefulInteractiveElement as _,
    Styled as _, Task, Window,
    assets::IconName,
    component::{ActiveTheme as _, Icon, Sizable as _, text::TextView},
    div,
    prelude::FluentBuilder as _,
    px,
};
use turbobook::{
    lsp::{
        LspBackend, LspClient, LspCompletion, LspDiagnostic, LspLocation, LspSeverity, discover_lsp,
    },
    protocol::{CellKind, CompletionItem, Reply, Request},
};

use crate::{
    appearance::Colors, connection::request, notebook::Notebook, preferences::current_lsp_backend,
};

const MAX_COMPLETIONS: usize = 60;
const MAX_DIAG_POLL_RETRIES: u8 = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CompletionSource {
    Runtime,
    Lsp,
}

impl CompletionSource {
    pub(crate) fn badge(self) -> &'static str {
        match self {
            Self::Runtime => "rt",
            Self::Lsp => "lsp",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct MergedCompletion {
    pub label: String,
    pub kind: String,
    pub detail: Option<String>,
    pub documentation: Option<String>,
    pub insert_text: String,
    pub source: CompletionSource,
}

#[derive(Clone, Debug)]
pub(crate) struct CompletionPopoverState {
    pub cell_id: String,
    pub anchor_offset: usize,
    pub prefix: String,
    pub items: Vec<MergedCompletion>,
    pub selected: usize,
    pub loading: bool,
    pub request_seq: u64,
}

impl CompletionPopoverState {
    pub(crate) fn move_selection(&mut self, delta: isize) {
        if self.items.is_empty() {
            self.selected = 0;
            return;
        }
        let len = self.items.len() as isize;
        let next = (self.selected as isize + delta).rem_euclid(len);
        self.selected = next as usize;
    }

    pub(crate) fn selected_item(&self) -> Option<&MergedCompletion> {
        self.items.get(self.selected)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct HoverPopupState {
    pub cell_id: String,
    pub content: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum DiagnosticsWaitOutcome {
    Ready(HashMap<String, Vec<LspDiagnostic>>),
    Pending,
    Cancelled,
    Closed,
}

struct SyncedLspClient {
    client: LspClient,
    synced_fingerprint: u64,
    synced_doc_version: Option<i32>,
}

impl SyncedLspClient {
    fn new(client: LspClient) -> Self {
        Self {
            client,
            synced_fingerprint: 0,
            synced_doc_version: None,
        }
    }

    fn is_synced_to(&self, fingerprint: u64) -> bool {
        self.synced_doc_version.is_some()
            && self.synced_doc_version == Some(self.client.document_version())
            && self.synced_fingerprint == fingerprint
    }

    fn ensure_synced(
        &mut self,
        fingerprint: u64,
        cells: &[(String, String)],
    ) -> anyhow::Result<(i32, bool)> {
        if self.is_synced_to(fingerprint) {
            return Ok((self.client.document_version(), false));
        }
        self.client.sync_cells(cells.to_vec())?;
        let version = self.client.document_version();
        self.synced_fingerprint = fingerprint;
        self.synced_doc_version = Some(version);
        Ok((version, true))
    }

    fn document_version(&self) -> i32 {
        self.client.document_version()
    }

    fn shutdown(&mut self) -> anyhow::Result<()> {
        self.client.shutdown()
    }
}

struct LspSyncOutcome {
    client: Arc<Mutex<SyncedLspClient>>,
    synced_ok: bool,
    doc_version: i32,
    diag_status: DiagnosticsWaitOutcome,
}

#[derive(Clone)]
struct CachedLspDocument {
    edit_generation: u64,
    fingerprint: u64,
    cells: Arc<Vec<(String, String)>>,
}

struct LspFingerprintSnapshot {
    edit_generation: u64,
    fingerprint: u64,
    has_cells: bool,
    cells: Arc<Vec<(String, String)>>,
}

struct PreparedLspSync {
    edit_generation: u64,
    cells: Option<Arc<Vec<(String, String)>>>,
    fp: u64,
    existing_client: Option<Arc<Mutex<SyncedLspClient>>>,
    needs_sync: bool,
    expected_doc_version: Option<i32>,
    root_dir: PathBuf,
    python: Option<PathBuf>,
    cancel: Arc<AtomicBool>,
    edit_gen_atomic: Arc<AtomicU64>,
}

#[derive(Clone, Debug)]
struct CachedDiagnostics {
    fingerprint: u64,
    doc_version: i32,
    diagnostics: HashMap<String, Vec<LspDiagnostic>>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum LspSyncActivity {
    #[default]
    Idle,
    /// Background sync is writing the updated document AND waiting for diagnostics.
    SyncingDocument,
    /// Document is already synced; background task is waiting for versioned diagnostics.
    WaitingDiagnostics,
}

#[derive(Default)]
enum LspState {
    Off,
    #[default]
    Unstarted,
    StartFailed,
    Starting {
        sync_pending: bool,
        activity: LspSyncActivity,
    },
    Ready {
        client: Arc<Mutex<SyncedLspClient>>,
        activity: LspSyncActivity,
        sync_pending: bool,
    },
}

impl LspState {
    fn client(&self) -> Option<Arc<Mutex<SyncedLspClient>>> {
        match self {
            Self::Ready { client, .. } => Some(Arc::clone(client)),
            _ => None,
        }
    }

    fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }

    fn is_starting(&self) -> bool {
        matches!(self, Self::Starting { .. })
    }

    fn is_start_failed(&self) -> bool {
        matches!(self, Self::StartFailed)
    }

    fn background_sync_in_flight(&self) -> bool {
        matches!(
            self,
            Self::Starting {
                activity: LspSyncActivity::SyncingDocument | LspSyncActivity::WaitingDiagnostics,
                ..
            } | Self::Ready {
                activity: LspSyncActivity::SyncingDocument | LspSyncActivity::WaitingDiagnostics,
                ..
            }
        )
    }

    #[cfg(test)]
    fn doc_write_in_flight(&self) -> bool {
        matches!(
            self,
            Self::Starting {
                activity: LspSyncActivity::SyncingDocument,
                ..
            } | Self::Ready {
                activity: LspSyncActivity::SyncingDocument,
                ..
            }
        )
    }

    #[cfg(test)]
    fn sync_pending(&self) -> bool {
        match self {
            Self::Starting { sync_pending, .. } | Self::Ready { sync_pending, .. } => *sync_pending,
            _ => false,
        }
    }

    fn mark_sync_pending(&mut self) {
        match self {
            Self::Starting { sync_pending, .. } | Self::Ready { sync_pending, .. } => {
                *sync_pending = true;
            }
            _ => {}
        }
    }

    fn take_sync_pending(&mut self) -> bool {
        match self {
            Self::Starting { sync_pending, .. } | Self::Ready { sync_pending, .. } => {
                std::mem::take(sync_pending)
            }
            _ => false,
        }
    }
}

#[derive(Default)]
pub(crate) struct LspManager {
    state: LspState,
    backend: LspBackend,
    python: Option<PathBuf>,
    config_generation: u64,
    cancel: Arc<AtomicBool>,
    edit_generation: u64,
    edit_gen_atomic: Arc<AtomicU64>,
    /// Cached `(edit_generation, document_fingerprint, cells)` so retries,
    /// finish checks, and interactive queries on an unchanged edit_generation never
    /// re-copy or re-hash all Python cells.
    cached_document: Option<CachedLspDocument>,
    document_fingerprint: u64,
    synced_doc_version: Option<i32>,
    initial_diag_wait_done_for_version: Option<i32>,
    diagnostics_fingerprint: u64,
    synced_fingerprint: u64,
    polling_fingerprint: u64,
    cached_diagnostics: Option<CachedDiagnostics>,
    pub diagnostics: HashMap<String, Vec<LspDiagnostic>>,
    pending_diag_polls: u8,
    debounce_task: Option<Task<()>>,
    diag_poll_task: Option<Task<()>>,
    active_sync_task: Option<Task<()>>,
    pub popover: Option<CompletionPopoverState>,
    pub hover: Option<HoverPopupState>,
    pub pending_go: bool,
    completion_seq: u64,
    #[cfg(test)]
    shadow_collect_count: std::cell::Cell<usize>,
    #[cfg(test)]
    force_connected_for_test: bool,
}

struct QueryLspClientOutcome {
    active_client: Option<Arc<Mutex<SyncedLspClient>>>,
    started_client: Option<Arc<Mutex<SyncedLspClient>>>,
    attempted_start: bool,
}

/// Resolve an existing LSP client or start one on demand for an interactive query
/// (`complete`, `hover`, or `definition`), aborting cleanly if the query is stale or cancelled.
fn ensure_lsp_client_for_query(
    existing_client: Option<Arc<Mutex<SyncedLspClient>>>,
    allow_start: bool,
    backend: LspBackend,
    python: Option<&Path>,
    root_dir: &Path,
    cancel: &AtomicBool,
    is_stale: &impl Fn() -> bool,
) -> QueryLspClientOutcome {
    if let Some(client) = existing_client {
        return QueryLspClientOutcome {
            active_client: Some(client),
            started_client: None,
            attempted_start: false,
        };
    }
    if !allow_start || is_stale() {
        return QueryLspClientOutcome {
            active_client: None,
            started_client: None,
            attempted_start: false,
        };
    }
    let Some(launch) = discover_lsp(backend, python) else {
        return QueryLspClientOutcome {
            active_client: None,
            started_client: None,
            attempted_start: !is_stale(),
        };
    };
    if is_stale() {
        return QueryLspClientOutcome {
            active_client: None,
            started_client: None,
            attempted_start: false,
        };
    }
    let started = LspClient::start(&launch, root_dir)
        .ok()
        .and_then(|mut client| {
            if cancel.load(Ordering::Acquire) {
                let _ = client.shutdown();
                return None;
            }
            Some(Arc::new(Mutex::new(SyncedLspClient::new(client))))
        });
    QueryLspClientOutcome {
        active_client: started.clone(),
        started_client: started,
        attempted_start: true,
    }
}

fn shutdown_client_in_bg(client: Arc<Mutex<SyncedLspClient>>, cx: &App) {
    cx.background_spawn(async move {
        if let Ok(mut guard) = client.lock() {
            let _ = guard.shutdown();
        }
    })
    .detach();
}

/// Validate `(synced_fingerprint, synced_doc_version)` under the client lock before running
/// an interactive LSP query (`complete`, `hover`, or `definition`), synchronizing `shadow_cells`
/// under the lock if the server's document disagrees with `shadow_fp`.
fn run_locked_lsp_query<T>(
    client: &Arc<Mutex<SyncedLspClient>>,
    shadow_fp: u64,
    shadow_cells: &[(String, String)],
    is_stale: impl Fn() -> bool,
    query: impl FnOnce(&LspClient) -> T,
    default: T,
) -> (T, Option<i32>) {
    if is_stale() {
        return (default, None);
    }
    let Ok(mut guard) = client.lock() else {
        return (default, None);
    };
    if is_stale() {
        return (default, None);
    }
    let mut synced_doc_version = None;
    if !guard.is_synced_to(shadow_fp) && !shadow_cells.is_empty() {
        match guard.ensure_synced(shadow_fp, shadow_cells) {
            Ok((ver, true)) => {
                synced_doc_version = Some(ver);
            }
            Ok((_, false)) => {}
            Err(_) => return (default, None),
        }
    }
    if is_stale() || !guard.is_synced_to(shadow_fp) {
        return (default, synced_doc_version);
    }
    (query(&guard.client), synced_doc_version)
}

/// Wait for `publishDiagnostics` matching `expected_doc_version`, distinguishing
/// `Ready(empty)` (confirmed zero errors), `Pending` (timed out while server alive),
/// `Cancelled` (superseded by newer edit or shutdown), and `Closed` (server exited/EOF).
fn wait_for_versioned_diagnostics(
    client: &LspClient,
    expected_doc_version: i32,
    timeout: Duration,
    cancel: &AtomicBool,
    edit_gen_atomic: &AtomicU64,
    expected_edit_gen: u64,
) -> DiagnosticsWaitOutcome {
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.load(Ordering::Acquire)
            || edit_gen_atomic.load(Ordering::Acquire) != expected_edit_gen
            || client.document_version() != expected_doc_version
        {
            return DiagnosticsWaitOutcome::Cancelled;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            if client.document_version() != expected_doc_version {
                return DiagnosticsWaitOutcome::Cancelled;
            }
            if client.is_closed() {
                return DiagnosticsWaitOutcome::Closed;
            }
            return match client.diagnostics_for_current_version() {
                Some(diags) => DiagnosticsWaitOutcome::Ready(diags),
                None => DiagnosticsWaitOutcome::Pending,
            };
        };
        let slice = remaining.min(Duration::from_millis(50));
        match client.wait_for_current_version_diagnostics_status(expected_doc_version, slice) {
            turbobook::lsp::DiagnosticsWaitResult::Ready(diags) => {
                return DiagnosticsWaitOutcome::Ready(diags);
            }
            turbobook::lsp::DiagnosticsWaitResult::Closed => {
                return DiagnosticsWaitOutcome::Closed;
            }
            turbobook::lsp::DiagnosticsWaitResult::Pending => {
                if client.document_version() != expected_doc_version {
                    return DiagnosticsWaitOutcome::Cancelled;
                }
            }
        }
        if Instant::now() >= deadline {
            return DiagnosticsWaitOutcome::Pending;
        }
    }
}

impl LspManager {
    fn background_sync_in_flight(&self) -> bool {
        self.state.background_sync_in_flight()
    }

    pub(crate) fn note_document_changed(&mut self) {
        self.edit_generation = self.edit_generation.wrapping_add(1);
        self.edit_gen_atomic
            .store(self.edit_generation, Ordering::Release);
        self.cached_document = None;
    }

    pub(crate) fn clear_popups(&mut self) {
        self.popover = None;
        self.hover = None;
        self.pending_go = false;
    }

    pub(crate) fn invalidate_diagnostics(&mut self) -> bool {
        self.diagnostics_fingerprint = 0;
        self.synced_fingerprint = 0;
        if self.diagnostics.is_empty() {
            false
        } else {
            self.diagnostics.clear();
            true
        }
    }

    pub(crate) fn shutdown(&mut self, cx: &App) {
        self.cancel.store(true, Ordering::Release);
        self.cancel = Arc::new(AtomicBool::new(false));
        self.config_generation = self.config_generation.wrapping_add(1);
        self.debounce_task.take();
        self.diag_poll_task.take();
        self.active_sync_task.take();
        let next_state = if self.backend == LspBackend::Off {
            LspState::Off
        } else {
            LspState::Unstarted
        };
        if let LspState::Ready { client, .. } = std::mem::replace(&mut self.state, next_state) {
            shutdown_client_in_bg(client, cx);
        }
        self.cached_document = None;
        self.document_fingerprint = 0;
        self.synced_doc_version = None;
        self.initial_diag_wait_done_for_version = None;
        self.diagnostics_fingerprint = 0;
        self.synced_fingerprint = 0;
        self.polling_fingerprint = 0;
        self.cached_diagnostics = None;
        self.diagnostics.clear();
        self.pending_diag_polls = 0;
        self.hover = None;
        if let Some(popover) = &mut self.popover {
            popover
                .items
                .retain(|item| item.source != CompletionSource::Lsp);
            if !popover.loading && popover.items.is_empty() {
                self.popover = None;
            } else if popover.selected >= popover.items.len() {
                popover.selected = 0;
            }
        }
    }
}

pub(crate) fn extract_completion_prefix(source: &str, byte_offset: usize) -> (usize, String) {
    let end = source.floor_char_boundary(byte_offset.min(source.len()));
    let before = &source[..end];
    let mut start = end;
    for (idx, ch) in before.char_indices().rev() {
        if ch.is_alphanumeric() || ch == '_' {
            start = idx;
        } else {
            break;
        }
    }
    (start, source[start..end].to_owned())
}

pub(crate) fn should_tab_trigger_completion(source: &str, byte_offset: usize) -> bool {
    let end = source.floor_char_boundary(byte_offset.min(source.len()));
    let before = &source[..end];
    let line_start = before.rfind('\n').map_or(0, |pos| pos + 1);
    let line_before = &before[line_start..];
    if line_before.trim().is_empty() {
        return false;
    }
    let Some(last) = line_before.chars().last() else {
        return false;
    };
    if last.is_alphanumeric() || matches!(last, '_' | '.' | '[') {
        return true;
    }
    if matches!(last, '\'' | '"') && line_before.contains('[') {
        return true;
    }
    false
}

pub(crate) fn byte_offset_to_line_col(source: &str, byte_offset: usize) -> (usize, usize) {
    let clamped = source.floor_char_boundary(byte_offset.min(source.len()));
    let prefix = &source[..clamped];
    let line = prefix.bytes().filter(|&b| b == b'\n').count();
    let line_start = prefix.rfind('\n').map_or(0, |idx| idx + 1);
    let col = prefix[line_start..].chars().count();
    (line, col)
}

pub(crate) fn line_col_to_byte_offset(
    source: &str,
    target_line: usize,
    target_col: usize,
) -> usize {
    let mut offset = 0;
    for (line_idx, raw_line) in source.split_inclusive('\n').enumerate() {
        if line_idx == target_line {
            let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
            let col_bytes = line
                .char_indices()
                .nth(target_col)
                .map_or(line.len(), |(idx, _)| idx);
            return offset + col_bytes;
        }
        offset += raw_line.len();
    }
    source.len()
}

pub(crate) fn merge_and_dedup(
    runtime: Vec<CompletionItem>,
    lsp: Vec<LspCompletion>,
    prefix: &str,
) -> Vec<MergedCompletion> {
    let mut by_label: HashMap<String, MergedCompletion> = HashMap::new();

    for item in runtime {
        if item.label.is_empty() {
            continue;
        }
        let insert_text = item
            .insert_text
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| item.label.clone());
        by_label
            .entry(item.label.clone())
            .or_insert(MergedCompletion {
                label: item.label,
                kind: item.kind,
                detail: item.detail,
                documentation: None,
                insert_text,
                source: CompletionSource::Runtime,
            });
    }

    for item in lsp {
        if item.label.is_empty() {
            continue;
        }
        let insert_text = item
            .insert_text
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| item.label.clone());
        match by_label.get_mut(&item.label) {
            Some(existing) => {
                // Runtime wins for source badge, but enrich missing metadata from LSP.
                if existing.kind.is_empty()
                    && let Some(kind) = item.kind
                {
                    existing.kind = kind;
                }
                if existing.detail.is_none() {
                    existing.detail = item.detail;
                }
                if existing.documentation.is_none() {
                    existing.documentation = item.documentation;
                }
            }
            None => {
                by_label.insert(
                    item.label.clone(),
                    MergedCompletion {
                        label: item.label,
                        kind: item.kind.unwrap_or_default(),
                        detail: item.detail,
                        documentation: item.documentation,
                        insert_text,
                        source: CompletionSource::Lsp,
                    },
                );
            }
        }
    }

    let needle_lower = prefix.to_ascii_lowercase();
    let mut items: Vec<MergedCompletion> = by_label
        .into_values()
        .filter(|item| {
            if needle_lower.is_empty() {
                return true;
            }
            item.label.to_ascii_lowercase().contains(&needle_lower)
        })
        .collect();

    items.sort_by(|a, b| {
        let rank = |item: &MergedCompletion| -> (u8, u8, usize) {
            let match_tier = if prefix.is_empty() || item.label.starts_with(prefix) {
                0
            } else if item.label.to_ascii_lowercase().starts_with(&needle_lower) {
                1
            } else {
                2
            };
            let source_tier = match item.source {
                CompletionSource::Runtime => 0,
                CompletionSource::Lsp => 1,
            };
            (match_tier, source_tier, item.label.len())
        };
        rank(a).cmp(&rank(b)).then_with(|| {
            a.label
                .to_ascii_lowercase()
                .cmp(&b.label.to_ascii_lowercase())
        })
    });
    items.truncate(MAX_COMPLETIONS);
    items
}

pub(crate) fn apply_completion(
    source: &str,
    anchor_offset: usize,
    cursor_offset: usize,
    item: &MergedCompletion,
) -> (String, usize) {
    let start = source.floor_char_boundary(anchor_offset.min(source.len()));
    let end = source.floor_char_boundary(cursor_offset.min(source.len()).max(start));
    let mut out = String::with_capacity(source.len() + item.insert_text.len());
    out.push_str(&source[..start]);
    out.push_str(&item.insert_text);
    let new_cursor = out.len();
    out.push_str(&source[end..]);
    (out, new_cursor)
}

pub(crate) fn cell_diagnostic_summary(diags: &[LspDiagnostic]) -> (usize, usize, String) {
    let mut errors = 0usize;
    let mut warnings = 0usize;
    let mut lines = Vec::with_capacity(diags.len().min(8));
    for diag in diags {
        match diag.severity {
            LspSeverity::Error => errors += 1,
            LspSeverity::Warning => warnings += 1,
            LspSeverity::Information | LspSeverity::Hint => {}
        }
        if lines.len() < 8 {
            let tag = match diag.severity {
                LspSeverity::Error => "error",
                LspSeverity::Warning => "warn",
                LspSeverity::Information => "info",
                LspSeverity::Hint => "hint",
            };
            lines.push(format!(
                "L{}:{} [{}] {}",
                diag.line + 1,
                diag.col + 1,
                tag,
                diag.message
            ));
        }
    }
    if diags.len() > 8 {
        lines.push(format!("+{} more", diags.len() - 8));
    }
    (errors, warnings, lines.join("\n"))
}

fn fingerprint_cells(cells: &[(String, String)]) -> u64 {
    let mut hasher = DefaultHasher::new();
    cells.hash(&mut hasher);
    hasher.finish()
}

impl Notebook {
    pub(crate) fn collect_python_shadow_cells(&self, cx: &App) -> Vec<(String, String)> {
        #[cfg(test)]
        self.lsp
            .shadow_collect_count
            .set(self.lsp.shadow_collect_count.get() + 1);
        let Some(state) = &self.state else {
            return Vec::new();
        };
        state
            .cells
            .iter()
            .filter(|cell| cell.kind == CellKind::Code)
            .map(|cell| {
                let source = self
                    .fields
                    .get(&cell.id)
                    .map(|f| f.input.read(cx).value().to_string())
                    .unwrap_or_else(|| cell.source.clone());
                (cell.id.clone(), source)
            })
            .collect()
    }

    fn lsp_root_dir(&self, cx: &App) -> PathBuf {
        self.bound_project_root(cx)
            .or_else(|| {
                self.path
                    .as_deref()
                    .and_then(|p| p.parent())
                    .map(ToOwned::to_owned)
            })
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."))
    }

    pub(crate) fn sync_lsp_preferences(&mut self, cx: &App) -> bool {
        let desired = current_lsp_backend(cx);
        let python = self.state.as_ref().map(|s| s.python.clone());
        if desired == LspBackend::Off {
            if self.lsp.backend != LspBackend::Off
                || !matches!(self.lsp.state, LspState::Off)
                || self.lsp.debounce_task.is_some()
                || self.lsp.diag_poll_task.is_some()
                || self.lsp.active_sync_task.is_some()
                || !self.lsp.diagnostics.is_empty()
                || self.lsp.hover.is_some()
            {
                self.lsp.backend = LspBackend::Off;
                self.lsp.shutdown(cx);
                self.lsp.state = LspState::Off;
                return true;
            }
            self.lsp.backend = LspBackend::Off;
            self.lsp.state = LspState::Off;
            return false;
        }
        if self.lsp.backend != desired || (python.is_some() && self.lsp.python != python) {
            self.lsp.backend = desired;
            self.lsp.python = python;
            self.lsp.shutdown(cx);
            self.lsp.state = LspState::Unstarted;
            return true;
        }
        if matches!(self.lsp.state, LspState::Off) {
            self.lsp.state = LspState::Unstarted;
        }
        false
    }

    fn install_lsp_client(&mut self, client: Arc<Mutex<SyncedLspClient>>, cx: &App) {
        let (sync_pending, activity) = match &self.lsp.state {
            LspState::Starting { sync_pending, .. } => (*sync_pending, LspSyncActivity::Idle),
            LspState::Ready {
                sync_pending,
                activity,
                ..
            } => (*sync_pending, *activity),
            _ => (false, LspSyncActivity::Idle),
        };
        let next = LspState::Ready {
            client: Arc::clone(&client),
            activity,
            sync_pending,
        };
        if let LspState::Ready { client: old, .. } = std::mem::replace(&mut self.lsp.state, next)
            && !Arc::ptr_eq(&old, &client)
        {
            shutdown_client_in_bg(old, cx);
        }
    }

    fn lsp_connected(&self) -> bool {
        #[cfg(test)]
        {
            self.connected() || self.lsp.force_connected_for_test
        }
        #[cfg(not(test))]
        {
            self.connected()
        }
    }

    /// Return the current `(edit_generation, fingerprint, has_cells, cells)` for
    /// Python cells, reusing the cached snapshot + `Arc<Vec<_>>` when `edit_generation`
    /// is unchanged so diagnostic waits and interactive queries never rescan unchanged text.
    fn current_lsp_fingerprint(&mut self, cx: &App) -> LspFingerprintSnapshot {
        let edit_gen = self.lsp.edit_generation;
        if let Some(cached) = self
            .lsp
            .cached_document
            .as_ref()
            .filter(|cached| cached.edit_generation == edit_gen)
        {
            return LspFingerprintSnapshot {
                edit_generation: edit_gen,
                fingerprint: cached.fingerprint,
                has_cells: !cached.cells.is_empty(),
                cells: Arc::clone(&cached.cells),
            };
        }
        let cells = self.collect_python_shadow_cells(cx);
        let has_cells = !cells.is_empty();
        let fp = if has_cells {
            fingerprint_cells(&cells)
        } else {
            0
        };
        let cells = Arc::new(cells);
        self.lsp.cached_document = Some(CachedLspDocument {
            edit_generation: edit_gen,
            fingerprint: fp,
            cells: Arc::clone(&cells),
        });
        LspFingerprintSnapshot {
            edit_generation: edit_gen,
            fingerprint: fp,
            has_cells,
            cells,
        }
    }

    pub(crate) fn schedule_lsp_sync(&mut self, window: &Window, cx: &mut Context<Self>) {
        // Lightweight per-keystroke invalidation: bump edit_generation and invalidate cached
        // fingerprint without copying or hashing any Python cells.
        self.lsp.note_document_changed();
        if self.sync_lsp_preferences(cx) {
            cx.notify();
        }
        if self.lsp.backend == LspBackend::Off || !self.lsp_connected() {
            return;
        }
        if self.lsp.state.is_start_failed() {
            // Startup already failed for this config generation; skip all keystroke work.
            return;
        }
        self.lsp.diag_poll_task.take();
        if self.lsp.invalidate_diagnostics() {
            cx.notify();
        }
        self.schedule_lsp_debounce(Duration::from_millis(350), window, cx);
    }

    fn prepare_debounced_lsp_sync(
        &mut self,
        config_gen: u64,
        cx: &mut Context<Self>,
    ) -> Option<PreparedLspSync> {
        if self.sync_lsp_preferences(cx) {
            cx.notify();
        }
        if self.lsp.config_generation != config_gen
            || self.lsp.backend == LspBackend::Off
            || !self.lsp_connected()
        {
            return None;
        }
        if self.lsp.background_sync_in_flight() || self.lsp.state.is_starting() {
            self.lsp.state.mark_sync_pending();
            return None;
        }
        if matches!(self.lsp.state, LspState::Off | LspState::StartFailed) {
            return None;
        }
        let LspFingerprintSnapshot {
            edit_generation: edit_gen,
            fingerprint: fp,
            has_cells,
            cells: cached_cells,
        } = self.current_lsp_fingerprint(cx);
        if !has_cells {
            self.lsp.cached_diagnostics = None;
            self.lsp.pending_diag_polls = 0;
            self.lsp.polling_fingerprint = 0;
            if self.lsp.invalidate_diagnostics() {
                cx.notify();
            }
            return None;
        }

        // Quick edit+undo reuse: if the debounced content hash matches the already-synced
        // document version on the server and we retained diagnostics for it, restore them
        // immediately instead of polling endlessly with no didChange.
        if self.lsp.state.is_ready()
            && self.lsp.document_fingerprint == fp
            && let Some(cached) = self.lsp.cached_diagnostics.as_ref()
            && cached.fingerprint == fp
            && self.lsp.synced_doc_version == Some(cached.doc_version)
        {
            self.lsp.diagnostics_fingerprint = fp;
            self.lsp.synced_fingerprint = fp;
            self.lsp.polling_fingerprint = fp;
            self.lsp.pending_diag_polls = 0;
            if self.lsp.diagnostics != cached.diagnostics {
                self.lsp.diagnostics = cached.diagnostics.clone();
                cx.notify();
            }
            return None;
        }

        let existing_client = self.lsp.state.client();
        let needs_sync = existing_client.is_none() || self.lsp.document_fingerprint != fp;
        if !needs_sync {
            if self.lsp.polling_fingerprint != fp {
                self.lsp.pending_diag_polls = 0;
                self.lsp.polling_fingerprint = fp;
            }
            let initial_wait_done = self.lsp.synced_doc_version.is_some()
                && self.lsp.initial_diag_wait_done_for_version == self.lsp.synced_doc_version;
            if initial_wait_done {
                if self.lsp.pending_diag_polls >= MAX_DIAG_POLL_RETRIES {
                    // Silent server already reached the exact retry limit for this document.
                    return None;
                }
                // Count each actual retry when it starts so we execute exact 8 retries with
                // zero wasted trailing timers (while allowing 1 initial wait first after a
                // query-first sync).
                self.lsp.pending_diag_polls += 1;
            }
        } else {
            self.lsp.pending_diag_polls = 0;
            self.lsp.polling_fingerprint = fp;
        }
        if self.lsp.diagnostics_fingerprint != fp && self.lsp.invalidate_diagnostics() {
            cx.notify();
        }
        let cells = needs_sync.then_some(cached_cells);
        let activity = if needs_sync {
            LspSyncActivity::SyncingDocument
        } else {
            LspSyncActivity::WaitingDiagnostics
        };
        match &mut self.lsp.state {
            LspState::Unstarted => {
                self.lsp.state = LspState::Starting {
                    sync_pending: false,
                    activity,
                };
            }
            LspState::Ready {
                activity: slot,
                sync_pending,
                ..
            } => {
                *slot = activity;
                *sync_pending = false;
            }
            LspState::Off | LspState::StartFailed | LspState::Starting { .. } => return None,
        }
        Some(PreparedLspSync {
            edit_generation: edit_gen,
            cells,
            fp,
            existing_client,
            needs_sync,
            expected_doc_version: self.lsp.synced_doc_version,
            root_dir: self.lsp_root_dir(cx),
            python: self.lsp.python.clone(),
            cancel: Arc::clone(&self.lsp.cancel),
            edit_gen_atomic: Arc::clone(&self.lsp.edit_gen_atomic),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_lsp_sync_result(
        &mut self,
        config_gen: u64,
        sync_edit_gen: u64,
        fp: u64,
        result: Option<LspSyncOutcome>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let prefs_changed = self.sync_lsp_preferences(cx);
        if self.lsp.config_generation != config_gen || self.lsp.backend == LspBackend::Off {
            if let Some(outcome) = result {
                shutdown_client_in_bg(outcome.client, cx);
            }
            if prefs_changed {
                cx.notify();
            }
            return;
        }
        self.lsp.active_sync_task = None;
        if let LspState::Ready { activity, .. } | LspState::Starting { activity, .. } =
            &mut self.lsp.state
        {
            *activity = LspSyncActivity::Idle;
        }
        let Some(LspSyncOutcome {
            client,
            synced_ok,
            doc_version,
            diag_status,
        }) = result
        else {
            match &mut self.lsp.state {
                LspState::Ready { sync_pending, .. } => {
                    if (std::mem::take(sync_pending) || self.lsp.edit_generation != sync_edit_gen)
                        && self.lsp.debounce_task.is_none()
                    {
                        self.schedule_lsp_debounce(Duration::from_millis(50), window, cx);
                    }
                }
                LspState::Starting { .. } | LspState::Unstarted => {
                    self.lsp.state = LspState::StartFailed;
                }
                LspState::Off | LspState::StartFailed => {}
            }
            return;
        };
        if matches!(diag_status, DiagnosticsWaitOutcome::Closed) {
            // Server exited/terminated: immediately drop the dead client and stop retrying.
            self.lsp.pending_diag_polls = 0;
            self.lsp.debounce_task.take();
            self.lsp.diag_poll_task.take();
            self.lsp.cached_diagnostics = None;
            self.lsp.document_fingerprint = 0;
            self.lsp.synced_doc_version = None;
            self.lsp.initial_diag_wait_done_for_version = None;
            if let LspState::Ready { client: old, .. } =
                std::mem::replace(&mut self.lsp.state, LspState::StartFailed)
                && !Arc::ptr_eq(&old, &client)
            {
                shutdown_client_in_bg(old, cx);
            }
            shutdown_client_in_bg(client, cx);
            if self.lsp.invalidate_diagnostics() {
                cx.notify();
            }
            return;
        }
        self.install_lsp_client(client, cx);
        if synced_ok
            && self
                .lsp
                .synced_doc_version
                .is_none_or(|cur| doc_version >= cur)
        {
            let version_changed = self.lsp.synced_doc_version != Some(doc_version)
                || self.lsp.document_fingerprint != fp;
            self.lsp.document_fingerprint = fp;
            self.lsp.synced_doc_version = Some(doc_version);
            if version_changed {
                self.lsp.cached_diagnostics = None;
                if self.lsp.initial_diag_wait_done_for_version != Some(doc_version) {
                    self.lsp.initial_diag_wait_done_for_version = None;
                }
            }
            if matches!(
                diag_status,
                DiagnosticsWaitOutcome::Ready(_) | DiagnosticsWaitOutcome::Pending
            ) {
                self.lsp.initial_diag_wait_done_for_version = Some(doc_version);
            }
            if let DiagnosticsWaitOutcome::Ready(ref resolved_diags) = diag_status {
                self.lsp.cached_diagnostics = Some(CachedDiagnostics {
                    fingerprint: fp,
                    doc_version,
                    diagnostics: resolved_diags.clone(),
                });
            }
        }
        // Validate against edit_generation directly without re-copying/re-hashing all cells.
        if self.lsp.edit_generation != sync_edit_gen {
            if self.lsp.invalidate_diagnostics() {
                cx.notify();
            }
            if self.lsp.state.take_sync_pending() || self.lsp.debounce_task.is_none() {
                self.schedule_lsp_debounce(Duration::from_millis(50), window, cx);
            }
            return;
        }
        if synced_ok {
            match diag_status {
                DiagnosticsWaitOutcome::Ready(diags) => {
                    self.lsp.diagnostics_fingerprint = fp;
                    self.lsp.synced_fingerprint = fp;
                    self.lsp.polling_fingerprint = fp;
                    self.lsp.pending_diag_polls = 0;
                    self.lsp.diag_poll_task.take();
                    if self.lsp.diagnostics != diags {
                        self.lsp.diagnostics = diags;
                        cx.notify();
                    }
                }
                DiagnosticsWaitOutcome::Pending => {
                    // Timed out waiting for version-matched diagnostics: suppress any pre-edit
                    // diagnostics and schedule the next retry only if we have not already run
                    // MAX_DIAG_POLL_RETRIES actual retries.
                    if !self.lsp.diagnostics.is_empty() {
                        self.lsp.diagnostics.clear();
                        cx.notify();
                    }
                    if self.lsp.polling_fingerprint != fp {
                        self.lsp.polling_fingerprint = fp;
                        self.lsp.pending_diag_polls = 0;
                    }
                    if self.lsp.pending_diag_polls < MAX_DIAG_POLL_RETRIES {
                        self.schedule_diag_poll(Duration::from_millis(250), window, cx);
                    }
                }
                DiagnosticsWaitOutcome::Cancelled | DiagnosticsWaitOutcome::Closed => {}
            }
        }
        if self.lsp.state.take_sync_pending() && self.lsp.debounce_task.is_none() {
            self.schedule_lsp_debounce(Duration::from_millis(50), window, cx);
        }
    }

    fn launch_prepared_lsp_sync(
        &mut self,
        config_gen: u64,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(prepared) = self.prepare_debounced_lsp_sync(config_gen, cx) else {
            return;
        };
        let backend = self.lsp.backend;
        let sync_edit_gen = prepared.edit_generation;
        let fp = prepared.fp;
        let bg = cx.background_executor().clone();
        // Stored separately from `debounce_task` so typing/undo while this sync is in flight
        // NEVER drops or aborts recording what version/fingerprint the server received.
        self.lsp.active_sync_task = Some(cx.spawn_in(window, async move |weak, cx| {
            let result = bg
                .spawn(async move {
                    run_lsp_background_sync(
                        backend,
                        prepared.python,
                        prepared.root_dir,
                        prepared.existing_client,
                        prepared.fp,
                        prepared.cells,
                        prepared.needs_sync,
                        prepared.expected_doc_version,
                        Duration::from_millis(400),
                        prepared.cancel,
                        prepared.edit_gen_atomic,
                        sync_edit_gen,
                    )
                })
                .await;
            let _ = weak.update_in(cx, |this, window, cx| {
                this.finish_lsp_sync_result(config_gen, sync_edit_gen, fp, result, window, cx);
            });
        }));
    }

    fn schedule_lsp_debounce(&mut self, delay: Duration, window: &Window, cx: &mut Context<Self>) {
        if self.sync_lsp_preferences(cx) {
            cx.notify();
        }
        if self.lsp.backend == LspBackend::Off || !self.lsp_connected() {
            return;
        }
        match &mut self.lsp.state {
            LspState::Starting { sync_pending, .. } => {
                *sync_pending = true;
                return;
            }
            LspState::Off | LspState::StartFailed => return,
            LspState::Unstarted | LspState::Ready { .. } => {}
        }
        let config_gen = self.lsp.config_generation;
        let timer = cx.background_executor().timer(delay);
        self.lsp.debounce_task = Some(cx.spawn_in(window, async move |weak, cx| {
            timer.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                this.lsp.debounce_task = None;
                this.launch_prepared_lsp_sync(config_gen, window, cx);
            });
        }));
    }

    fn schedule_diag_poll(&mut self, delay: Duration, window: &Window, cx: &mut Context<Self>) {
        if self.sync_lsp_preferences(cx) {
            cx.notify();
        }
        if self.lsp.backend == LspBackend::Off || !self.lsp_connected() {
            return;
        }
        let config_gen = self.lsp.config_generation;
        let timer = cx.background_executor().timer(delay);
        self.lsp.diag_poll_task = Some(cx.spawn_in(window, async move |weak, cx| {
            timer.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                this.lsp.diag_poll_task = None;
                this.launch_prepared_lsp_sync(config_gen, window, cx);
            });
        }));
    }

    fn claim_lsp_query_start(
        &mut self,
        has_python_cells: bool,
    ) -> (Option<Arc<Mutex<SyncedLspClient>>>, bool) {
        if self.lsp.backend == LspBackend::Off || !has_python_cells {
            return (None, false);
        }
        if let Some(client) = self.lsp.state.client() {
            return (Some(client), false);
        }
        if matches!(self.lsp.state, LspState::Unstarted) {
            self.lsp.state = LspState::Starting {
                sync_pending: false,
                activity: LspSyncActivity::Idle,
            };
            (None, true)
        } else {
            (None, false)
        }
    }

    /// Reconcile LSP client/version state after a completion, hover, or definition query.
    /// Returns `true` iff `query_edit_gen` still matches the live document (so UI results are
    /// fresh), resyncs if an obsolete query synced older text or skipped startup while stale,
    /// and schedules diagnostic polling whenever the query advanced `synced_doc_version`.
    #[allow(clippy::too_many_arguments)]
    fn finish_lsp_query_sync(
        &mut self,
        config_gen: u64,
        query_edit_gen: u64,
        fp: u64,
        will_start_lsp: bool,
        attempted_start: bool,
        started_client: Option<Arc<Mutex<SyncedLspClient>>>,
        synced_doc_version: Option<i32>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let prefs_changed = self.sync_lsp_preferences(cx);
        if self.lsp.config_generation != config_gen || self.lsp.backend == LspBackend::Off {
            if let Some(client) = started_client {
                shutdown_client_in_bg(client, cx);
            }
            if prefs_changed {
                cx.notify();
            }
            return false;
        }
        let mut had_sync_pending = false;
        let mut version_advanced = false;
        if let Some(client) = started_client {
            self.install_lsp_client(client, cx);
            if let Some(ver) = synced_doc_version {
                self.lsp.document_fingerprint = fp;
                self.lsp.synced_doc_version = Some(ver);
                self.lsp.initial_diag_wait_done_for_version = None;
                self.lsp.cached_diagnostics = None;
                version_advanced = true;
            }
        } else {
            if will_start_lsp {
                had_sync_pending = self.lsp.state.take_sync_pending();
                if matches!(self.lsp.state, LspState::Starting { .. }) {
                    self.lsp.state = if attempted_start {
                        LspState::StartFailed
                    } else {
                        LspState::Unstarted
                    };
                }
            }
            if self.lsp.state.is_ready()
                && let Some(ver) = synced_doc_version
                && self.lsp.synced_doc_version.is_none_or(|cur| ver >= cur)
            {
                self.lsp.document_fingerprint = fp;
                self.lsp.synced_doc_version = Some(ver);
                self.lsp.initial_diag_wait_done_for_version = None;
                self.lsp.cached_diagnostics = None;
                version_advanced = true;
            }
        }
        had_sync_pending |= self.lsp.state.take_sync_pending();

        if self.lsp.edit_generation != query_edit_gen {
            // Obsolete query finished after further edits: never apply stale UI results,
            // and force a resync if this query synced older text onto the server or skipped
            // LSP startup due to staleness.
            if version_advanced || had_sync_pending || (will_start_lsp && !attempted_start) {
                self.schedule_lsp_debounce(Duration::from_millis(50), window, cx);
            }
            return false;
        }

        if had_sync_pending {
            self.schedule_lsp_debounce(Duration::from_millis(50), window, cx);
        } else if version_advanced {
            // Query synced the latest document version on the server: cancel any now-redundant
            // edit debounce and schedule a diagnostic poll so diagnostics are never stranded.
            self.lsp.debounce_task.take();
            self.lsp.polling_fingerprint = fp;
            self.lsp.pending_diag_polls = 0;
            self.schedule_diag_poll(Duration::from_millis(100), window, cx);
        }
        true
    }

    pub(crate) fn dismiss_completion_popover(&mut self, cx: &mut Context<Self>) {
        if self.lsp.popover.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn dismiss_hover_popup(&mut self, cx: &mut Context<Self>) {
        if self.lsp.hover.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn trigger_completion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cell_id = self.active.clone();
        if self
            .cell(&cell_id)
            .is_some_and(|cell| cell.kind != CellKind::Code)
        {
            return;
        }
        let Some(field) = self.fields.get(&cell_id) else {
            return;
        };
        let (source, cursor_offset) = {
            let input = field.input.read(cx);
            (input.value().to_string(), input.cursor())
        };
        let (anchor_offset, prefix) = extract_completion_prefix(&source, cursor_offset);
        let (line, col) = byte_offset_to_line_col(&source, cursor_offset);

        self.sync_lsp_preferences(cx);
        self.lsp.completion_seq = self.lsp.completion_seq.wrapping_add(1);
        let seq = self.lsp.completion_seq;
        self.lsp.hover = None;
        self.lsp.popover = Some(CompletionPopoverState {
            cell_id: cell_id.clone(),
            anchor_offset,
            prefix: prefix.clone(),
            items: Vec::new(),
            selected: 0,
            loading: true,
            request_seq: seq,
        });
        cx.notify();

        let runtime_client = self.connection_client();
        let has_published_cell = self.cell(&cell_id).is_some();
        let backend = self.lsp.backend;
        let config_gen = self.lsp.config_generation;
        let cancel = Arc::clone(&self.lsp.cancel);
        let edit_gen_atomic = Arc::clone(&self.lsp.edit_gen_atomic);
        let LspFingerprintSnapshot {
            edit_generation: query_edit_gen,
            fingerprint: shadow_fp,
            has_cells: has_python_cells,
            cells: shadow_cells,
        } = if backend != LspBackend::Off {
            self.current_lsp_fingerprint(cx)
        } else {
            LspFingerprintSnapshot {
                edit_generation: self.lsp.edit_generation,
                fingerprint: 0,
                has_cells: false,
                cells: Arc::new(Vec::new()),
            }
        };
        let (lsp_client, will_start_lsp) = self.claim_lsp_query_start(has_python_cells);
        let python = self.lsp.python.clone();
        let root_dir = self.lsp_root_dir(cx);
        let cell_id_bg = cell_id.clone();
        let source_bg = source.clone();
        let prefix_bg = prefix.clone();

        let task = cx.background_spawn(async move {
            let runtime_items = if let Some(client) = runtime_client
                && has_published_cell
            {
                match request(
                    &client,
                    Request::Complete {
                        cell: cell_id_bg.clone(),
                        line,
                        col,
                        source: Some(source_bg),
                    },
                ) {
                    Ok(Reply::Completions(items)) => items,
                    _ => Vec::new(),
                }
            } else {
                Vec::new()
            };

            let is_stale = || {
                cancel.load(Ordering::Acquire)
                    || edit_gen_atomic.load(Ordering::Acquire) != query_edit_gen
            };
            let QueryLspClientOutcome {
                active_client,
                started_client,
                attempted_start,
            } = if backend != LspBackend::Off && has_python_cells {
                ensure_lsp_client_for_query(
                    lsp_client,
                    will_start_lsp,
                    backend,
                    python.as_deref(),
                    &root_dir,
                    &cancel,
                    &is_stale,
                )
            } else {
                QueryLspClientOutcome {
                    active_client: None,
                    started_client: None,
                    attempted_start: false,
                }
            };
            let (lsp_items, synced_doc_version) = if let Some(client) = active_client {
                run_locked_lsp_query(
                    &client,
                    shadow_fp,
                    &shadow_cells,
                    is_stale,
                    |lsp| lsp.complete(&cell_id_bg, line, col).unwrap_or_default(),
                    Vec::new(),
                )
            } else {
                (Vec::new(), None)
            };

            let merged = merge_and_dedup(runtime_items.clone(), lsp_items, &prefix_bg);
            let runtime_only = merge_and_dedup(runtime_items, Vec::new(), &prefix_bg);
            (
                merged,
                runtime_only,
                started_client,
                shadow_fp,
                synced_doc_version,
                attempted_start,
            )
        });

        cx.spawn_in(window, async move |weak, cx| {
            let (merged, runtime_only, started_client, fp, synced_doc_version, attempted_start) =
                task.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                let query_fresh = this.finish_lsp_query_sync(
                    config_gen,
                    query_edit_gen,
                    fp,
                    will_start_lsp,
                    attempted_start,
                    started_client,
                    synced_doc_version,
                    window,
                    cx,
                );
                let Some(popover) = this.lsp.popover.as_mut() else {
                    return;
                };
                if popover.request_seq != seq {
                    return;
                }
                let items = if query_fresh { merged } else { runtime_only };
                popover.loading = false;
                if items.is_empty() {
                    this.lsp.popover = None;
                } else {
                    popover.items = items;
                    popover.selected = 0;
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn accept_completion(
        &mut self,
        index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(popover) = self.lsp.popover.take() else {
            return;
        };
        let item = match index {
            Some(ix) => popover.items.get(ix),
            None => popover.selected_item(),
        };
        let Some(item) = item else {
            cx.notify();
            return;
        };
        let cell_id = popover.cell_id.clone();
        let Some(field) = self.fields.get_mut(&cell_id) else {
            cx.notify();
            return;
        };
        let current_source = field.input.read(cx).value().to_string();
        let current_cursor = field.input.read(cx).cursor();
        let replace_start = popover.anchor_offset.min(current_cursor);
        let (updated, new_cursor) =
            apply_completion(&current_source, replace_start, current_cursor, item);
        field.input.update(cx, |input, cx| {
            input.replace_all(updated.clone(), window, cx);
            input.set_selected_range(new_cursor..new_cursor, cx);
        });
        let insert = field.mode() == turbobook::editor::Mode::Insert
            || self.editing_mode == crate::preferences::EditingMode::Standard;
        field.editor_mut().sync(&updated, new_cursor, insert);
        self.bump_field_edit_generation(&cell_id);
        self.remeasure(&cell_id);
        self.note_draft_public(window, cx);
        self.schedule_lsp_sync(window, cx);
        cx.notify();
    }

    pub(crate) fn trigger_lsp_hover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_lsp_preferences(cx);
        let backend = self.lsp.backend;
        if backend == LspBackend::Off {
            self.message = Some("Python LSP is turned off in Settings → Editor.".into());
            cx.notify();
            return;
        }
        let cell_id = self.active.clone();
        let Some(field) = self.fields.get(&cell_id) else {
            return;
        };
        let (source, cursor_offset) = {
            let input = field.input.read(cx);
            (input.value().to_string(), input.cursor())
        };
        let (line, col) = byte_offset_to_line_col(&source, cursor_offset);
        let LspFingerprintSnapshot {
            edit_generation: query_edit_gen,
            fingerprint: shadow_fp,
            has_cells: has_python_cells,
            cells: shadow_cells,
        } = self.current_lsp_fingerprint(cx);
        if !has_python_cells {
            return;
        }
        let config_gen = self.lsp.config_generation;
        let cancel = Arc::clone(&self.lsp.cancel);
        let edit_gen_atomic = Arc::clone(&self.lsp.edit_gen_atomic);
        let (lsp_client, allow_start) = self.claim_lsp_query_start(has_python_cells);
        let python = self.lsp.python.clone();
        let root_dir = self.lsp_root_dir(cx);
        let cell_id_bg = cell_id.clone();

        let task = cx.background_spawn(async move {
            let is_stale = || {
                cancel.load(Ordering::Acquire)
                    || edit_gen_atomic.load(Ordering::Acquire) != query_edit_gen
            };
            let QueryLspClientOutcome {
                active_client,
                started_client,
                attempted_start,
            } = ensure_lsp_client_for_query(
                lsp_client,
                allow_start,
                backend,
                python.as_deref(),
                &root_dir,
                &cancel,
                &is_stale,
            );
            let (hover, synced_doc_version) = if let Some(client) = active_client {
                run_locked_lsp_query(
                    &client,
                    shadow_fp,
                    &shadow_cells,
                    is_stale,
                    |lsp| lsp.hover(&cell_id_bg, line, col).ok().flatten(),
                    None,
                )
            } else {
                (None, None)
            };
            (
                hover,
                started_client,
                shadow_fp,
                synced_doc_version,
                attempted_start,
            )
        });

        cx.spawn_in(window, async move |weak, cx| {
            let (hover, started_client, fp, synced_doc_version, attempted_start) = task.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                if !this.finish_lsp_query_sync(
                    config_gen,
                    query_edit_gen,
                    fp,
                    allow_start,
                    attempted_start,
                    started_client,
                    synced_doc_version,
                    window,
                    cx,
                ) {
                    return;
                }
                this.lsp.hover = hover
                    .filter(|content| !content.trim().is_empty())
                    .map(|content| HoverPopupState { cell_id, content });
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn trigger_lsp_definition(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_lsp_preferences(cx);
        let backend = self.lsp.backend;
        if backend == LspBackend::Off {
            return;
        }
        let cell_id = self.active.clone();
        let Some(field) = self.fields.get(&cell_id) else {
            return;
        };
        let (source, cursor_offset) = {
            let input = field.input.read(cx);
            (input.value().to_string(), input.cursor())
        };
        let (line, col) = byte_offset_to_line_col(&source, cursor_offset);
        let LspFingerprintSnapshot {
            edit_generation: query_edit_gen,
            fingerprint: shadow_fp,
            has_cells: has_python_cells,
            cells: shadow_cells,
        } = self.current_lsp_fingerprint(cx);
        if !has_python_cells {
            return;
        }
        let config_gen = self.lsp.config_generation;
        let cancel = Arc::clone(&self.lsp.cancel);
        let edit_gen_atomic = Arc::clone(&self.lsp.edit_gen_atomic);
        let (lsp_client, allow_start) = self.claim_lsp_query_start(has_python_cells);
        let python = self.lsp.python.clone();
        let root_dir = self.lsp_root_dir(cx);
        let cell_id_bg = cell_id.clone();

        let task = cx.background_spawn(async move {
            let is_stale = || {
                cancel.load(Ordering::Acquire)
                    || edit_gen_atomic.load(Ordering::Acquire) != query_edit_gen
            };
            let QueryLspClientOutcome {
                active_client,
                started_client,
                attempted_start,
            } = ensure_lsp_client_for_query(
                lsp_client,
                allow_start,
                backend,
                python.as_deref(),
                &root_dir,
                &cancel,
                &is_stale,
            );
            let (location, synced_doc_version) = if let Some(client) = active_client {
                run_locked_lsp_query(
                    &client,
                    shadow_fp,
                    &shadow_cells,
                    is_stale,
                    |lsp| lsp.definition(&cell_id_bg, line, col).ok().flatten(),
                    None,
                )
            } else {
                (None, None)
            };
            (
                location,
                started_client,
                shadow_fp,
                synced_doc_version,
                attempted_start,
            )
        });

        cx.spawn_in(window, async move |weak, cx| {
            let (location, started_client, fp, synced_doc_version, attempted_start) = task.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                if !this.finish_lsp_query_sync(
                    config_gen,
                    query_edit_gen,
                    fp,
                    allow_start,
                    attempted_start,
                    started_client,
                    synced_doc_version,
                    window,
                    cx,
                ) {
                    return;
                }
                match location {
                    Some(LspLocation::Cell {
                        cell_id: target_cell,
                        line,
                        col,
                    }) => {
                        this.jump_to_cell_position(&target_cell, line, col, window, cx);
                    }
                    Some(LspLocation::External { path, line, col }) => {
                        #[cfg(not(feature = "mac-app-store"))]
                        if is_safe_external_definition_path(&path) {
                            let _ = std::process::Command::new("open")
                                .arg("--")
                                .arg(&path)
                                .spawn();
                        }
                        this.message = Some(format!(
                            "Definition: {}:{}:{}",
                            path.display(),
                            line + 1,
                            col + 1
                        ));
                        cx.notify();
                    }
                    None => {}
                }
            });
        })
        .detach();
    }

    pub(crate) fn jump_to_cell_position(
        &mut self,
        cell_id: &str,
        line: usize,
        col: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.cell(cell_id).is_none() {
            return;
        }
        self.enter_now(cell_id, false, true, window, cx);
        if let Some(field) = self.fields.get_mut(cell_id) {
            let source = field.input.read(cx).value().to_string();
            let offset = line_col_to_byte_offset(&source, line, col);
            field.input.update(cx, |input, cx| {
                input.set_selected_range(offset..offset, cx);
            });
            let insert = field.mode() == turbobook::editor::Mode::Insert;
            field.editor_mut().position(offset, insert);
        }
        cx.notify();
    }

    pub(crate) fn render_completion_popover(
        &self,
        cell_id: &str,
        colors: Colors,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let popover = self.lsp.popover.as_ref().filter(|p| p.cell_id == cell_id)?;
        let mono = cx.theme().mono_font_family.clone();
        let mut list = div()
            .id("completion-popover-list")
            .max_h(px(210.))
            .overflow_y_scroll()
            .flex()
            .flex_col();

        if popover.loading && popover.items.is_empty() {
            list = list.child(
                div()
                    .px_2()
                    .py_1()
                    .font_family(mono.clone())
                    .text_size(px(11.))
                    .text_color(colors.muted)
                    .child("Completing…"),
            );
        } else {
            for (ix, item) in popover.items.iter().enumerate() {
                let selected = ix == popover.selected;
                let badge = item.source.badge();
                let badge_color = match item.source {
                    CompletionSource::Runtime => colors.success,
                    CompletionSource::Lsp => colors.accent,
                };
                list = list.child(
                    div()
                        .id(("completion-item", ix))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .h(px(24.))
                        .px_2()
                        .cursor_pointer()
                        .when(selected, |el| el.bg(colors.accent.opacity(0.18)))
                        .when(!selected, |el| el.hover(|s| s.bg(colors.ink(0.06))))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.accept_completion(Some(ix), window, cx);
                        }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .min_w_0()
                                .flex_1()
                                .child(
                                    div()
                                        .font_family(mono.clone())
                                        .text_size(px(12.))
                                        .font_weight(if selected {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(colors.foreground)
                                        .truncate()
                                        .child(item.label.clone()),
                                )
                                .when_some(item.detail.clone(), |el, detail| {
                                    el.child(
                                        div()
                                            .font_family(mono.clone())
                                            .text_size(px(10.))
                                            .text_color(colors.muted)
                                            .truncate()
                                            .child(detail),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .flex_shrink_0()
                                .when(!item.kind.is_empty(), |el| {
                                    el.child(
                                        div()
                                            .font_family(mono.clone())
                                            .text_size(px(10.))
                                            .text_color(colors.muted)
                                            .child(item.kind.clone()),
                                    )
                                })
                                .child(
                                    div()
                                        .px(px(4.))
                                        .py(px(1.))
                                        .bg(badge_color.opacity(0.14))
                                        .font_family(mono.clone())
                                        .text_size(px(9.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(badge_color)
                                        .child(badge),
                                ),
                        ),
                );
            }
        }

        let count_text = if popover.prefix.is_empty() {
            format!("{} items", popover.items.len())
        } else {
            format!("{} items · {}", popover.items.len(), popover.prefix)
        };
        let footer = div()
            .flex()
            .items_center()
            .justify_between()
            .h(px(20.))
            .px_2()
            .border_t_1()
            .border_color(colors.hairline())
            .bg(colors.ink(0.03))
            .font_family(mono)
            .text_size(px(10.))
            .text_color(colors.muted)
            .child(count_text)
            .child("↑↓  ↩  Esc");

        Some(
            div()
                .id("completion-popover")
                .w(px(360.))
                .max_w_full()
                .mt(px(2.))
                .border_1()
                .border_color(colors.stroke())
                .bg(colors.overlay)
                .shadow_md()
                .flex()
                .flex_col()
                .child(list)
                .child(footer)
                .into_any_element(),
        )
    }

    pub(crate) fn render_hover_popup(
        &self,
        cell_id: &str,
        colors: Colors,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let hover = self.lsp.hover.as_ref().filter(|h| h.cell_id == cell_id)?;
        let mono = cx.theme().mono_font_family.clone();
        Some(
            div()
                .id("lsp-hover-popup")
                .w_full()
                .max_w(px(560.))
                .mt(px(4.))
                .border_1()
                .border_color(colors.stroke())
                .bg(colors.overlay)
                .shadow_md()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .h(px(24.))
                        .px_2()
                        .border_b_1()
                        .border_color(colors.hairline())
                        .bg(colors.ink(0.03))
                        .child(
                            div()
                                .font_family(mono)
                                .text_size(px(10.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.accent)
                                .child("HOVER"),
                        )
                        .child(
                            div()
                                .id("close-hover-popup")
                                .size(px(18.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .text_color(colors.muted)
                                .hover(|s| s.bg(colors.ink(0.08)).text_color(colors.foreground))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.dismiss_hover_popup(cx);
                                }))
                                .child(Icon::new(IconName::Close).xsmall()),
                        ),
                )
                .child(
                    div()
                        .id("lsp-hover-body")
                        .max_h(px(220.))
                        .overflow_y_scroll()
                        .px_3()
                        .py_2()
                        .child(TextView::markdown(
                            (
                                ElementId::from("lsp-hover-md"),
                                SharedString::from(cell_id.to_owned()),
                            ),
                            hover.content.clone(),
                        )),
                )
                .into_any_element(),
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn run_lsp_background_sync(
    backend: LspBackend,
    python: Option<PathBuf>,
    root_dir: PathBuf,
    existing_client: Option<Arc<Mutex<SyncedLspClient>>>,
    fp: u64,
    cells: Option<Arc<Vec<(String, String)>>>,
    needs_sync: bool,
    expected_doc_version: Option<i32>,
    diag_timeout: Duration,
    cancel: Arc<AtomicBool>,
    edit_gen_atomic: Arc<AtomicU64>,
    sync_edit_gen: u64,
) -> Option<LspSyncOutcome> {
    if cancel.load(Ordering::Acquire) {
        return None;
    }
    let client = match existing_client {
        Some(client) => client,
        None => {
            let launch = discover_lsp(backend, python.as_deref())?;
            if cancel.load(Ordering::Acquire) {
                return None;
            }
            let mut started = LspClient::start(&launch, &root_dir).ok()?;
            if cancel.load(Ordering::Acquire) {
                let _ = started.shutdown();
                return None;
            }
            Arc::new(Mutex::new(SyncedLspClient::new(started)))
        }
    };
    if cancel.load(Ordering::Acquire) {
        return None;
    }
    let (synced_ok, doc_version, diag_status) = {
        let mut guard = client.lock().ok()?;
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        if edit_gen_atomic.load(Ordering::Acquire) != sync_edit_gen {
            return Some(LspSyncOutcome {
                client: Arc::clone(&client),
                synced_ok: false,
                doc_version: guard.document_version(),
                diag_status: DiagnosticsWaitOutcome::Cancelled,
            });
        }
        let synced_ok = if needs_sync {
            match cells.as_deref() {
                Some(cells) if !cells.is_empty() => guard.ensure_synced(fp, cells).is_ok(),
                _ => guard.is_synced_to(fp),
            }
        } else {
            if !guard.is_synced_to(fp) {
                return None;
            }
            true
        };
        let doc_version = guard.document_version();
        if !synced_ok {
            (false, doc_version, DiagnosticsWaitOutcome::Closed)
        } else if !needs_sync && expected_doc_version.is_some_and(|v| v != doc_version) {
            return None;
        } else {
            let diag_status = wait_for_versioned_diagnostics(
                &guard.client,
                doc_version,
                diag_timeout,
                &cancel,
                &edit_gen_atomic,
                sync_edit_gen,
            );
            (true, doc_version, diag_status)
        }
    };
    Some(LspSyncOutcome {
        client,
        synced_ok,
        doc_version,
        diag_status,
    })
}

#[cfg(any(test, not(feature = "mac-app-store")))]
const BLOCKED_EXTERNAL_OPEN_EXTENSIONS: &[&str] = &[
    "app",
    "command",
    "sh",
    "bash",
    "zsh",
    "tool",
    "action",
    "workflow",
    "scpt",
    "applescript",
    "pkg",
    "mpkg",
    "dmg",
    "terminal",
    "inetloc",
    "webloc",
    "fileloc",
    "url",
];

#[cfg(any(test, not(feature = "mac-app-store")))]
fn is_safe_external_definition_path(path: &std::path::Path) -> bool {
    if !path.is_absolute() || path.is_dir() {
        return false;
    }
    if path
        .to_str()
        .is_some_and(|s| s.is_empty() || s.chars().any(char::is_control))
    {
        return false;
    }
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let lower = ext.to_ascii_lowercase();
        if BLOCKED_EXTERNAL_OPEN_EXTENSIONS.contains(&lower.as_str()) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_and_deduplicates_runtime_and_lsp_completions_with_runtime_priority() {
        let runtime = vec![
            CompletionItem {
                label: "revenue".into(),
                kind: "column".into(),
                detail: Some("float64".into()),
                insert_text: None,
                source: "runtime".into(),
            },
            CompletionItem {
                label: "reset_index".into(),
                kind: "".into(),
                detail: None,
                insert_text: None,
                source: "runtime".into(),
            },
        ];
        let lsp = vec![
            LspCompletion {
                label: "reset_index".into(),
                kind: Some("method".into()),
                detail: Some("(drop: bool = False) -> DataFrame".into()),
                documentation: Some("Reset index".into()),
                insert_text: None,
                sort_text: None,
            },
            LspCompletion {
                label: "rename".into(),
                kind: Some("method".into()),
                detail: Some("Rename axes".into()),
                documentation: None,
                insert_text: None,
                sort_text: None,
            },
            LspCompletion {
                label: "other".into(),
                kind: Some("variable".into()),
                detail: None,
                documentation: None,
                insert_text: None,
                sort_text: None,
            },
        ];

        let merged = merge_and_dedup(runtime, lsp, "re");
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].label, "revenue");
        assert_eq!(merged[0].source, CompletionSource::Runtime);
        assert_eq!(merged[0].source.badge(), "rt");

        assert_eq!(merged[1].label, "reset_index");
        assert_eq!(merged[1].source, CompletionSource::Runtime);
        // Enriched from LSP when runtime omitted kind/detail/doc
        assert_eq!(merged[1].kind, "method");
        assert_eq!(
            merged[1].detail.as_deref(),
            Some("(drop: bool = False) -> DataFrame")
        );

        assert_eq!(merged[2].label, "rename");
        assert_eq!(merged[2].source, CompletionSource::Lsp);
        assert_eq!(merged[2].source.badge(), "lsp");
    }

    #[test]
    fn completion_prefix_tab_trigger_navigation_and_application_work() {
        assert_eq!(extract_completion_prefix("df.rev", 6), (3, "rev".into()));
        assert_eq!(extract_completion_prefix("df['rev", 7), (4, "rev".into()));
        assert_eq!(extract_completion_prefix("df.", 3), (3, "".into()));

        assert!(!should_tab_trigger_completion("    ", 4));
        assert!(!should_tab_trigger_completion("x = 1\n  ", 8));
        assert!(should_tab_trigger_completion("df.", 3));
        assert!(should_tab_trigger_completion("df.rev", 6));
        assert!(should_tab_trigger_completion("df['", 4));

        assert_eq!(byte_offset_to_line_col("abc\ndefg", 6), (1, 2));
        assert_eq!(line_col_to_byte_offset("abc\ndefg", 1, 2), 6);

        let mut popover = CompletionPopoverState {
            cell_id: "c1".into(),
            anchor_offset: 3,
            prefix: "rev".into(),
            items: vec![
                MergedCompletion {
                    label: "revenue".into(),
                    kind: "column".into(),
                    detail: None,
                    documentation: None,
                    insert_text: "revenue".into(),
                    source: CompletionSource::Runtime,
                },
                MergedCompletion {
                    label: "reverse".into(),
                    kind: "method".into(),
                    detail: None,
                    documentation: None,
                    insert_text: "reverse".into(),
                    source: CompletionSource::Lsp,
                },
            ],
            selected: 0,
            loading: false,
            request_seq: 1,
        };
        popover.move_selection(1);
        assert_eq!(popover.selected, 1);
        popover.move_selection(1);
        assert_eq!(popover.selected, 0);
        popover.move_selection(-1);
        assert_eq!(popover.selected, 1);

        let (applied, cursor) =
            apply_completion("df.rev + 1", 3, 6, popover.selected_item().unwrap());
        assert_eq!(applied, "df.reverse + 1");
        assert_eq!(cursor, 10);
    }

    #[test]
    fn summarizes_lsp_diagnostics_counts_and_tooltip() {
        let diags = vec![
            LspDiagnostic {
                line: 0,
                col: 4,
                end_line: 0,
                end_col: 7,
                severity: LspSeverity::Error,
                code: None,
                source: Some("ty".into()),
                message: "Undefined name `foo`".into(),
            },
            LspDiagnostic {
                line: 2,
                col: 0,
                end_line: 2,
                end_col: 5,
                severity: LspSeverity::Warning,
                code: None,
                source: Some("ty".into()),
                message: "Unused import".into(),
            },
        ];
        let (errors, warnings, tip) = cell_diagnostic_summary(&diags);
        assert_eq!((errors, warnings), (1, 1));
        assert!(tip.contains("L1:5 [error] Undefined name `foo`"));
        assert!(tip.contains("L3:1 [warn] Unused import"));
    }

    #[gpui_kit::test]
    fn completion_popover_renders_navigates_and_accepts_into_editor(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{base::Root, size};

        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(960.), px(620.)), |window, cx| {
            let book = cx.new(|cx| {
                let mut book = Notebook::unconnected(None, cx);
                book.receive(crate::notebook::tests::state(1, "df.re"), window, cx);
                book.enter_now("cell", true, false, window, cx);
                let input = book.fields["cell"].input.clone();
                input.update(cx, |ed, cx| ed.set_selected_range(5..5, cx));
                book.lsp.popover = Some(CompletionPopoverState {
                    cell_id: "cell".into(),
                    anchor_offset: 3,
                    prefix: "re".into(),
                    items: vec![
                        MergedCompletion {
                            label: "revenue".into(),
                            kind: "column".into(),
                            detail: Some("float64".into()),
                            documentation: None,
                            insert_text: "revenue".into(),
                            source: CompletionSource::Runtime,
                        },
                        MergedCompletion {
                            label: "reset_index".into(),
                            kind: "method".into(),
                            detail: Some("() -> DataFrame".into()),
                            documentation: None,
                            insert_text: "reset_index".into(),
                            source: CompletionSource::Lsp,
                        },
                    ],
                    selected: 0,
                    loading: false,
                    request_seq: 1,
                });
                book
            });
            Root::new(book, window, cx)
        });
        cx.update_window(window.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .unwrap();

        cx.simulate_keystrokes(*window, "down enter");
        cx.update_window(window.into(), |root, _, cx| {
            let root = root.downcast::<Root>().unwrap();
            let book = root.read(cx).view().clone().downcast::<Notebook>().unwrap();
            let book = book.read(cx);
            assert!(book.lsp.popover.is_none());
            assert_eq!(book.fields["cell"].input.read(cx).value(), "df.reset_index");
        })
        .unwrap();
    }

    fn spawn_fake_lsp_client(root: &std::path::Path) -> Arc<Mutex<SyncedLspClient>> {
        use std::os::unix::fs::PermissionsExt as _;
        let script_path = root.join("fake_lsp.py");
        let script = r#"#!/usr/bin/env python3
import json, sys

def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        k, _, v = line.decode("utf-8").partition(":")
        headers[k.strip().lower()] = v.strip()
    length = int(headers.get("content-length", "0"))
    body = sys.stdin.buffer.read(length)
    return json.loads(body.decode("utf-8"))

def send_msg(obj):
    raw = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(raw)}\r\n\r\n".encode("ascii") + raw)
    sys.stdout.buffer.flush()

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    if method == "initialize":
        send_msg({"jsonrpc": "2.0", "id": msg["id"], "result": {"capabilities": {}}})
    elif method == "shutdown":
        send_msg({"jsonrpc": "2.0", "id": msg["id"], "result": None})
    elif method == "exit":
        break
"#;
        std::fs::write(&script_path, script).unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();
        let launch =
            turbobook::lsp::LspLaunch::new(LspBackend::Ty, &script_path, Vec::<String>::new());
        Arc::new(Mutex::new(SyncedLspClient::new(
            LspClient::start(&launch, root).unwrap(),
        )))
    }

    #[gpui_kit::test]
    fn turning_lsp_off_rejects_inflight_startup_and_clears_open_notebook(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join("settings.json");
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::preferences::load(settings_path.clone(), cx).unwrap();
        });
        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.receive(crate::notebook::tests::state(1, "x = 1"), w, cx);
            book
        });
        cx.run_until_parked();

        let client = spawn_fake_lsp_client(dir.path());
        let (config_gen, sync_edit_gen, fp) = window
            .update(cx, |book, _, cx| {
                book.sync_lsp_preferences(cx);
                book.lsp.state = LspState::Starting {
                    sync_pending: false,
                    activity: LspSyncActivity::Idle,
                };
                book.lsp.diagnostics.insert(
                    "cell".into(),
                    vec![LspDiagnostic {
                        line: 0,
                        col: 0,
                        end_line: 0,
                        end_col: 1,
                        severity: LspSeverity::Error,
                        code: None,
                        source: Some("ty".into()),
                        message: "stale".into(),
                    }],
                );
                let fp = fingerprint_cells(&book.collect_python_shadow_cells(cx));
                (book.lsp.config_generation, book.lsp.edit_generation, fp)
            })
            .unwrap();

        // Turn LSP Off via Preferences (as Settings does): open notebook invalidates immediately.
        cx.update(|cx| {
            let mut prefs = crate::preferences::Preferences::current(cx);
            prefs.lsp_backend = LspBackend::Off;
            prefs.save(cx).unwrap();
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                assert_eq!(book.lsp.backend, LspBackend::Off);
                assert!(matches!(book.lsp.state, LspState::Off));
                assert!(!book.lsp.state.is_starting());
                assert!(book.lsp.diagnostics.is_empty());
                assert!(book.lsp.state.client().is_none());

                // Even if an in-flight startup callback now completes with the old config_gen,
                // live preference checking rejects and shuts down the newly started client.
                book.finish_lsp_sync_result(
                    config_gen,
                    sync_edit_gen,
                    fp,
                    Some(LspSyncOutcome {
                        client: Arc::clone(&client),
                        synced_ok: true,
                        doc_version: 1,
                        diag_status: DiagnosticsWaitOutcome::Ready(HashMap::new()),
                    }),
                    w,
                    cx,
                );
                assert!(book.lsp.state.client().is_none());
                assert_eq!(book.lsp.backend, LspBackend::Off);
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn lsp_sync_clears_stale_diagnostics_on_edit_and_timeout_until_fresh_diagnostics_arrive(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.receive(crate::notebook::tests::state(1, "unknown_var"), w, cx);
            book.enter_now("cell", false, false, w, cx);
            book
        });
        cx.run_until_parked();

        let client = spawn_fake_lsp_client(dir.path());
        window
            .update(cx, |book, w, cx| {
                book.lsp.force_connected_for_test = true;
                book.sync_lsp_preferences(cx);
                let config_gen = book.lsp.config_generation;
                let gen_old = book.lsp.edit_generation;
                let old_fp = fingerprint_cells(&book.collect_python_shadow_cells(cx));
                let old_diag = LspDiagnostic {
                    line: 0,
                    col: 0,
                    end_line: 0,
                    end_col: 11,
                    severity: LspSeverity::Error,
                    code: None,
                    source: Some("ty".into()),
                    message: "Undefined name `unknown_var`".into(),
                };
                let mut old_map = HashMap::new();
                old_map.insert("cell".into(), vec![old_diag]);
                book.finish_lsp_sync_result(
                    config_gen,
                    gen_old,
                    old_fp,
                    Some(LspSyncOutcome {
                        client: Arc::clone(&client),
                        synced_ok: true,
                        doc_version: 1,
                        diag_status: DiagnosticsWaitOutcome::Ready(old_map),
                    }),
                    w,
                    cx,
                );
                assert_eq!(book.lsp.diagnostics.len(), 1);
                assert_eq!(book.lsp.synced_fingerprint, old_fp);

                // Edit cell so the document fingerprint changes: stale diagnostics must clear
                // without copying/hashing cells on keystroke.
                let before_collects = book.lsp.shadow_collect_count.get();
                book.fields["cell"].input.update(cx, |input, cx| {
                    input.set_value("known_var = 1", w, cx);
                });
                book.lsp.note_document_changed();
                book.lsp.invalidate_diagnostics();
                assert_eq!(book.lsp.shadow_collect_count.get(), before_collects);
                assert!(
                    book.lsp.diagnostics.is_empty(),
                    "pre-edit diagnostics must be suppressed once document changes"
                );
                let gen_new = book.lsp.edit_generation;
                let new_fp = fingerprint_cells(&book.collect_python_shadow_cells(cx));
                assert_ne!(new_fp, old_fp);

                // Simulate >400ms wait timeout (`Pending`): must NOT store stale diagnostics or
                // mark synced_fingerprint as caught up, and schedules Retry #1 (counting on start).
                book.finish_lsp_sync_result(
                    config_gen,
                    gen_new,
                    new_fp,
                    Some(LspSyncOutcome {
                        client: Arc::clone(&client),
                        synced_ok: true,
                        doc_version: 2,
                        diag_status: DiagnosticsWaitOutcome::Pending,
                    }),
                    w,
                    cx,
                );
                assert!(book.lsp.diagnostics.is_empty());
                assert_ne!(book.lsp.synced_fingerprint, new_fp);
                assert_eq!(book.lsp.document_fingerprint, new_fp);
                assert_eq!(book.lsp.synced_doc_version, Some(2));
                assert_eq!(book.lsp.pending_diag_polls, 0);
                assert!(book.lsp.diag_poll_task.is_some());

                // Once fresh matching diagnostics finally arrive (`Ready(empty)`),
                // store them and mark synced.
                book.finish_lsp_sync_result(
                    config_gen,
                    gen_new,
                    new_fp,
                    Some(LspSyncOutcome {
                        client: Arc::clone(&client),
                        synced_ok: true,
                        doc_version: 2,
                        diag_status: DiagnosticsWaitOutcome::Ready(HashMap::new()),
                    }),
                    w,
                    cx,
                );
                assert!(book.lsp.diagnostics.is_empty());
                assert_eq!(book.lsp.synced_fingerprint, new_fp);
                assert_eq!(book.lsp.diagnostics_fingerprint, new_fp);
                assert_eq!(book.lsp.pending_diag_polls, 0);
                assert!(book.lsp.diag_poll_task.is_none());
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn lsp_silent_server_stops_after_eight_retries_and_quick_edit_undo_reuses_cache(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.receive(crate::notebook::tests::state(1, "x = bad"), w, cx);
            book.enter_now("cell", false, false, w, cx);
            book
        });
        cx.run_until_parked();

        let client = spawn_fake_lsp_client(dir.path());
        window
            .update(cx, |book, w, cx| {
                book.lsp.force_connected_for_test = true;
                book.sync_lsp_preferences(cx);
                book.install_lsp_client(Arc::clone(&client), cx);
                let config_gen = book.lsp.config_generation;

                // 0. Per-keystroke schedule_lsp_sync bumps edit_generation with ZERO cell copying/hashing!
                let before_collects = book.lsp.shadow_collect_count.get();
                let before_gen = book.lsp.edit_generation;
                book.schedule_lsp_sync(w, cx);
                book.schedule_lsp_sync(w, cx);
                assert_eq!(book.lsp.edit_generation, before_gen + 2);
                assert_eq!(
                    book.lsp.shadow_collect_count.get(),
                    before_collects,
                    "keystroke schedule_lsp_sync must never copy or hash Python cells"
                );

                // 1. Silent server never publishes diagnostics:
                // - Initial sync scans cells ONCE (P2 #8) and starts with pending_diag_polls == 0.
                // - Exactly MAX_DIAG_POLL_RETRIES (8) actual retries run, each counting when it
                //   starts, with ZERO redundant cell scans across all 8 retries + finishes!
                // - After retry #8 finishes Pending, NO 9th timer is scheduled (P3)!
                let first_prep = book
                    .prepare_debounced_lsp_sync(config_gen, cx)
                    .expect("initial sync must proceed");
                let fp_a = first_prep.fp;
                let gen_a = first_prep.edit_generation;
                assert!(first_prep.needs_sync, "first tick for doc A needs didOpen/didChange");
                assert_eq!(book.lsp.pending_diag_polls, 0);
                let collects_after_initial = book.lsp.shadow_collect_count.get();
                assert_eq!(
                    collects_after_initial,
                    before_collects + 1,
                    "initial sync must collect Python cells exactly once"
                );

                // Initial sync times out -> schedules Retry #1.
                book.finish_lsp_sync_result(
                    config_gen,
                    gen_a,
                    fp_a,
                    Some(LspSyncOutcome {
                        client: Arc::clone(&client),
                        synced_ok: true,
                        doc_version: 1,
                        diag_status: DiagnosticsWaitOutcome::Pending,
                    }),
                    w,
                    cx,
                );
                assert_eq!(book.lsp.pending_diag_polls, 0);
                assert!(book.lsp.diag_poll_task.is_some());

                for expected_retry in 1..=MAX_DIAG_POLL_RETRIES {
                    book.lsp.diag_poll_task.take();
                    let retry_prep = book
                        .prepare_debounced_lsp_sync(config_gen, cx)
                        .expect("retry tick 1..=8 must proceed");
                    assert!(!retry_prep.needs_sync, "retry tick must not resend didChange");
                    assert!(
                        retry_prep.cells.is_none(),
                        "retry tick must not copy Python cells"
                    );
                    assert_eq!(book.lsp.pending_diag_polls, expected_retry);
                    book.finish_lsp_sync_result(
                        config_gen,
                        gen_a,
                        fp_a,
                        Some(LspSyncOutcome {
                            client: Arc::clone(&client),
                            synced_ok: true,
                            doc_version: 1,
                            diag_status: DiagnosticsWaitOutcome::Pending,
                        }),
                        w,
                        cx,
                    );
                    if expected_retry < MAX_DIAG_POLL_RETRIES {
                        assert!(
                            book.lsp.diag_poll_task.is_some(),
                            "retry {expected_retry} < 8 must schedule next retry"
                        );
                    } else {
                        assert!(
                            book.lsp.diag_poll_task.is_none(),
                            "after exact 8th retry finishes Pending, must NOT schedule a 9th wasted timer"
                        );
                    }
                }
                // All 8 retries + 9 finish calls + completion fingerprint lookup MUST add ZERO cell scans!
                let cached = book.current_lsp_fingerprint(cx);
                assert_eq!(cached.edit_generation, gen_a);
                assert_eq!(cached.fingerprint, fp_a);
                assert!(cached.has_cells);
                assert!(!cached.cells.is_empty());
                assert_eq!(
                    book.lsp.shadow_collect_count.get(),
                    collects_after_initial,
                    "retries, finishes, and queries on unchanged edit_generation must reuse cached fingerprint with zero cell copies"
                );
                assert!(
                    book.prepare_debounced_lsp_sync(config_gen, cx).is_none(),
                    "silent server must stop polling after exact 8 retries"
                );
                assert_eq!(book.lsp.pending_diag_polls, MAX_DIAG_POLL_RETRIES);

                // 2. Deliver confirmed diagnostics for doc A (version 1).
                let diag_a = LspDiagnostic {
                    line: 0,
                    col: 4,
                    end_line: 0,
                    end_col: 7,
                    severity: LspSeverity::Error,
                    code: None,
                    source: Some("ty".into()),
                    message: "Undefined `bad`".into(),
                };
                let mut map_a = HashMap::new();
                map_a.insert("cell".into(), vec![diag_a.clone()]);
                book.finish_lsp_sync_result(
                    config_gen,
                    gen_a,
                    fp_a,
                    Some(LspSyncOutcome {
                        client: Arc::clone(&client),
                        synced_ok: true,
                        doc_version: 1,
                        diag_status: DiagnosticsWaitOutcome::Ready(map_a),
                    }),
                    w,
                    cx,
                );
                assert_eq!(book.lsp.diagnostics.get("cell").map(Vec::len), Some(1));

                // 3. User edits A -> B (clears visible display without copying cells or wiping cache),
                // then immediately undoes B -> A before 350ms debounce fires.
                let collects_before_edit = book.lsp.shadow_collect_count.get();
                book.fields["cell"]
                    .input
                    .update(cx, |i, cx| i.set_value("x = bad2", w, cx));
                book.schedule_lsp_sync(w, cx);
                assert!(book.lsp.diagnostics.is_empty());
                assert_eq!(book.lsp.shadow_collect_count.get(), collects_before_edit);

                // Undo back to A before debounce fires.
                book.fields["cell"]
                    .input
                    .update(cx, |i, cx| i.set_value("x = bad", w, cx));
                book.schedule_lsp_sync(w, cx);
                assert_eq!(book.lsp.shadow_collect_count.get(), collects_before_edit);

                // Debounce fires ONCE: sees content hash == fp_a == synced doc A (v1) and reuses
                // cached diagnostics without sending another sync or polling!
                let reuse_prep = book.prepare_debounced_lsp_sync(config_gen, cx);
                assert!(
                    reuse_prep.is_none(),
                    "quick edit+undo back to synced content must reuse cache instead of polling"
                );
                assert_eq!(book.lsp.diagnostics.get("cell"), Some(&vec![diag_a]));

                // 4. Disabling LSP mid-request immediately cancels the shared AtomicBool and strips
                // LSP items from any open completion popover.
                let inflight_cancel = Arc::clone(&book.lsp.cancel);
                book.lsp.popover = Some(CompletionPopoverState {
                    cell_id: "cell".into(),
                    anchor_offset: 0,
                    prefix: "".into(),
                    items: vec![
                        MergedCompletion {
                            label: "rt_sym".into(),
                            kind: "var".into(),
                            detail: None,
                            documentation: None,
                            insert_text: "rt_sym".into(),
                            source: CompletionSource::Runtime,
                        },
                        MergedCompletion {
                            label: "lsp_sym".into(),
                            kind: "func".into(),
                            detail: None,
                            documentation: None,
                            insert_text: "lsp_sym".into(),
                            source: CompletionSource::Lsp,
                        },
                    ],
                    selected: 1,
                    loading: false,
                    request_seq: 1,
                });
                book.lsp.shutdown(cx);
                assert!(
                    inflight_cancel.load(Ordering::Acquire),
                    "shutdown/disable must cancel in-flight LSP background work immediately"
                );
                let remaining = &book.lsp.popover.as_ref().unwrap().items;
                assert_eq!(remaining.len(), 1);
                assert_eq!(remaining[0].source, CompletionSource::Runtime);
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn lsp_undo_during_inflight_sync_and_stale_query_always_resync_and_poll_diagnostics(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.receive(crate::notebook::tests::state(1, "x = doc_a"), w, cx);
            book.enter_now("cell", false, false, w, cx);
            book
        });
        cx.run_until_parked();

        let client = spawn_fake_lsp_client(dir.path());
        window
            .update(cx, |book, w, cx| {
                book.lsp.force_connected_for_test = true;
                book.sync_lsp_preferences(cx);
                book.install_lsp_client(Arc::clone(&client), cx);
                let config_gen = book.lsp.config_generation;

                // Initial sync of doc A (v1) with confirmed diagnostics.
                let prep_a = book.prepare_debounced_lsp_sync(config_gen, cx).unwrap();
                let fp_a = prep_a.fp;
                let mut map_a = HashMap::new();
                map_a.insert(
                    "cell".into(),
                    vec![LspDiagnostic {
                        line: 0,
                        col: 4,
                        end_line: 0,
                        end_col: 9,
                        severity: LspSeverity::Error,
                        code: None,
                        source: Some("ty".into()),
                        message: "doc_a error".into(),
                    }],
                );
                book.finish_lsp_sync_result(
                    config_gen,
                    prep_a.edit_generation,
                    fp_a,
                    Some(LspSyncOutcome {
                        client: Arc::clone(&client),
                        synced_ok: true,
                        doc_version: 1,
                        diag_status: DiagnosticsWaitOutcome::Ready(map_a),
                    }),
                    w,
                    cx,
                );
                assert_eq!(book.lsp.document_fingerprint, fp_a);

                // 1. P2 #10: Edit A -> B and start B's sync (in flight at ~350ms).
                book.fields["cell"]
                    .input
                    .update(cx, |i, cx| i.set_value("x = doc_b", w, cx));
                book.schedule_lsp_sync(w, cx);
                let prep_b = book.prepare_debounced_lsp_sync(config_gen, cx).unwrap();
                let fp_b = prep_b.fp;
                assert_ne!(fp_b, fp_a);
                assert!(book.lsp.state.doc_write_in_flight());
                assert!(book.lsp.state.background_sync_in_flight());

                // At ~375ms WHILE B's sync is still in flight, user undoes B -> A!
                // Separate debounce timer MUST NOT abort/drop B's active sync tracking!
                book.fields["cell"]
                    .input
                    .update(cx, |i, cx| i.set_value("x = doc_a", w, cx));
                book.schedule_lsp_sync(w, cx);
                assert!(book.lsp.state.doc_write_in_flight());
                assert!(book.lsp.debounce_task.is_some());
                // Even if debounce fires while B is still in flight, it defers via sync_pending.
                assert!(book.prepare_debounced_lsp_sync(config_gen, cx).is_none());
                assert!(book.lsp.state.sync_pending());

                // B's in-flight sync now completes having sent doc_b (v2) to the server!
                book.finish_lsp_sync_result(
                    config_gen,
                    prep_b.edit_generation,
                    fp_b,
                    Some(LspSyncOutcome {
                        client: Arc::clone(&client),
                        synced_ok: true,
                        doc_version: 2,
                        diag_status: DiagnosticsWaitOutcome::Cancelled,
                    }),
                    w,
                    cx,
                );
                // Bookkeeping accurately reflects server is on doc_b (v2), NOT doc_a (v1)!
                assert!(!book.lsp.state.doc_write_in_flight());
                assert!(!book.lsp.state.background_sync_in_flight());
                assert_eq!(book.lsp.document_fingerprint, fp_b);
                assert_eq!(book.lsp.synced_doc_version, Some(2));
                assert!(book.lsp.cached_diagnostics.is_none());

                // Next debounce for doc_a sees document_fingerprint (fp_b) != fp_a, so it
                // MUST resynchronize doc_a (needs_sync == true) instead of leaving server on B!
                let prep_resync_a = book
                    .prepare_debounced_lsp_sync(config_gen, cx)
                    .expect("must resynchronize doc_a after B synced in flight");
                assert!(prep_resync_a.needs_sync);
                assert_eq!(prep_resync_a.fp, fp_a);
                book.finish_lsp_sync_result(
                    config_gen,
                    prep_resync_a.edit_generation,
                    fp_a,
                    Some(LspSyncOutcome {
                        client: Arc::clone(&client),
                        synced_ok: true,
                        doc_version: 3,
                        diag_status: DiagnosticsWaitOutcome::Ready(HashMap::new()),
                    }),
                    w,
                    cx,
                );
                assert_eq!(book.lsp.document_fingerprint, fp_a);
                assert_eq!(book.lsp.synced_doc_version, Some(3));

                // 2. Seam P2-4 + Verifier #99 #5:
                // (a) Fresh completion/hover/definition query that advances synced_doc_version
                // MUST schedule a diagnostic poll so diagnostics are never stranded.
                book.fields["cell"]
                    .input
                    .update(cx, |i, cx| i.set_value("x = doc_c", w, cx));
                book.schedule_lsp_sync(w, cx);
                let snap_c = book.current_lsp_fingerprint(cx);
                let (gen_c, fp_c) = (snap_c.edit_generation, snap_c.fingerprint);
                book.lsp.diag_poll_task.take();
                let fresh = book.finish_lsp_query_sync(
                    config_gen,
                    gen_c,
                    fp_c,
                    false,
                    false,
                    None,
                    Some(4),
                    w,
                    cx,
                );
                assert!(fresh);
                assert_eq!(book.lsp.document_fingerprint, fp_c);
                assert_eq!(book.lsp.synced_doc_version, Some(4));
                assert!(
                    book.lsp.diag_poll_task.is_some(),
                    "query advancing synced_doc_version must schedule diagnostic polling"
                );

                // (b) Stale query whose edit_generation was superseded after it synced old text
                // MUST return false (blocking stale hover/definition/completion application) AND
                // schedule a resync for the newer text!
                book.fields["cell"]
                    .input
                    .update(cx, |i, cx| i.set_value("x = doc_d", w, cx));
                book.schedule_lsp_sync(w, cx);
                book.lsp.debounce_task.take();
                let stale_ok = book.finish_lsp_query_sync(
                    config_gen,
                    gen_c, // obsolete edit_generation!
                    fp_c,
                    false,
                    false,
                    None,
                    Some(5),
                    w,
                    cx,
                );
                assert!(
                    !stale_ok,
                    "obsolete query must NOT apply stale hover/definition/completion results"
                );
                assert!(
                    book.lsp.debounce_task.is_some(),
                    "obsolete query that synced old text must trigger resync of current text"
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn stale_query_before_lsp_startup_does_not_lock_out_subsequent_startup(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.receive(crate::notebook::tests::state(1, "x = 1"), w, cx);
            book.enter_now("cell", false, false, w, cx);
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                book.lsp.force_connected_for_test = true;
                book.sync_lsp_preferences(cx);
                let config_gen = book.lsp.config_generation;
                assert!(matches!(book.lsp.state, LspState::Unstarted));

                // Simulate a completion/hover/definition query that claimed `will_start_lsp = true`
                // (`LspState::Starting`) before any client started.
                let snap_before = book.current_lsp_fingerprint(cx);
                let (client_opt, will_start) = book.claim_lsp_query_start(true);
                assert!(client_opt.is_none());
                assert!(will_start);
                assert!(book.lsp.state.is_starting());

                // Before the background task reaches `discover_lsp` / `LspClient::start`, a
                // keystroke bumps `edit_generation` (so `is_stale()` aborts with `attempted_start = false`).
                book.fields["cell"]
                    .input
                    .update(cx, |i, cx| i.set_value("x = 2", w, cx));
                book.schedule_lsp_sync(w, cx);
                book.lsp.debounce_task.take();

                let stale_ok = book.finish_lsp_query_sync(
                    config_gen,
                    snap_before.edit_generation,
                    snap_before.fingerprint,
                    true,  // will_start_lsp
                    false, // attempted_start: skipped due to is_stale()!
                    None,
                    None,
                    w,
                    cx,
                );
                assert!(!stale_ok);
                assert!(
                    !book.lsp.state.is_starting(),
                    "stale query must leave LspState::Starting"
                );
                assert!(
                    matches!(book.lsp.state, LspState::Unstarted),
                    "stale query that aborted before startup MUST return to Unstarted and never lock out LSP"
                );
                assert!(
                    book.lsp.debounce_task.is_some(),
                    "stale query that skipped startup must reschedule debounce so LSP can start"
                );

                // Subsequent debounced sync MUST proceed with startup (`needs_sync == true`).
                let prepared = book
                    .prepare_debounced_lsp_sync(config_gen, cx)
                    .expect("subsequent LSP startup must not be locked out");
                assert!(prepared.needs_sync);
                assert!(prepared.existing_client.is_none());
                assert!(book.lsp.state.is_starting());
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn lsp_exited_server_returns_closed_immediately_without_busy_wait_or_retries(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("exiting_lsp.py");
        // Fake LSP server that completes initialize, reads didOpen, then exits immediately!
        let script = r#"#!/usr/bin/env python3
import json, sys

def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        k, _, v = line.decode("utf-8").partition(":")
        headers[k.strip().lower()] = v.strip()
    length = int(headers.get("content-length", "0"))
    body = sys.stdin.buffer.read(length)
    return json.loads(body.decode("utf-8"))

def send_msg(obj):
    raw = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(raw)}\r\n\r\n".encode("ascii") + raw)
    sys.stdout.buffer.flush()

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    if method == "initialize":
        send_msg({"jsonrpc": "2.0", "id": msg["id"], "result": {"capabilities": {}}})
    elif method == "textDocument/didOpen":
        sys.exit(0)
"#;
        std::fs::write(&script_path, script).unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();
        let launch =
            turbobook::lsp::LspLaunch::new(LspBackend::Ty, &script_path, Vec::<String>::new());
        let client = Arc::new(Mutex::new(SyncedLspClient::new(
            LspClient::start(&launch, dir.path()).unwrap(),
        )));

        // Trigger didOpen so the fake server exits immediately; wait briefly for EOF.
        {
            let mut guard = client.lock().unwrap();
            let cells = vec![("cell".into(), "x = 1".into())];
            let fp = fingerprint_cells(&cells);
            guard.ensure_synced(fp, &cells).unwrap();
            std::thread::sleep(Duration::from_millis(60));
            let cancel = AtomicBool::new(false);
            let edit_gen = AtomicU64::new(1);
            let started = Instant::now();
            let outcome = wait_for_versioned_diagnostics(
                &guard.client,
                1,
                Duration::from_millis(400),
                &cancel,
                &edit_gen,
                1,
            );
            let elapsed = started.elapsed();
            assert_eq!(
                outcome,
                DiagnosticsWaitOutcome::Closed,
                "exited LSP server must return Closed immediately"
            );
            assert!(
                elapsed < Duration::from_millis(150),
                "exited LSP server must NOT busy-wait for 400ms (elapsed={elapsed:?})"
            );
        }

        // Verify finish_lsp_sync_result stops all retries and drops the dead client on Closed!
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.receive(crate::notebook::tests::state(1, "x = 1"), w, cx);
            book
        });
        cx.run_until_parked();
        window
            .update(cx, |book, w, cx| {
                book.lsp.force_connected_for_test = true;
                book.sync_lsp_preferences(cx);
                book.install_lsp_client(Arc::clone(&client), cx);
                let config_gen = book.lsp.config_generation;
                let snap = book.current_lsp_fingerprint(cx);
                let (edit_gen, fp) = (snap.edit_generation, snap.fingerprint);
                book.finish_lsp_sync_result(
                    config_gen,
                    edit_gen,
                    fp,
                    Some(LspSyncOutcome {
                        client: Arc::clone(&client),
                        synced_ok: true,
                        doc_version: 1,
                        diag_status: DiagnosticsWaitOutcome::Closed,
                    }),
                    w,
                    cx,
                );
                assert!(book.lsp.state.client().is_none());
                assert!(book.lsp.diag_poll_task.is_none());
                assert!(book.lsp.debounce_task.is_none());
                assert_eq!(book.lsp.pending_diag_polls, 0);
                assert!(book.lsp.state.is_start_failed());
            })
            .unwrap();
    }

    #[test]
    fn versioned_diagnostics_distinguishes_stale_pending_from_confirmed_empty_and_honors_cancel() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("versioned_lsp.py");
        // Fake LSP server:
        // - On didOpen (v1): does NOT publish immediately.
        // - On didChange (v2): FIRST publishes a stale v1 error, then after 120ms publishes v2 empty [].
        let script = r#"#!/usr/bin/env python3
import json, sys, threading, time

lock = threading.Lock()

def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        k, _, v = line.decode("utf-8").partition(":")
        headers[k.strip().lower()] = v.strip()
    length = int(headers.get("content-length", "0"))
    body = sys.stdin.buffer.read(length)
    return json.loads(body.decode("utf-8"))

def send_msg(obj):
    raw = json.dumps(obj).encode("utf-8")
    with lock:
        sys.stdout.buffer.write(f"Content-Length: {len(raw)}\r\n\r\n".encode("ascii") + raw)
        sys.stdout.buffer.flush()

def delayed_publish(uri, version, diags, delay):
    time.sleep(delay)
    send_msg({
        "jsonrpc": "2.0",
        "method": "textDocument/publishDiagnostics",
        "params": {"uri": uri, "version": version, "diagnostics": diags},
    })

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    if method == "initialize":
        send_msg({"jsonrpc": "2.0", "id": msg["id"], "result": {"capabilities": {}}})
    elif method == "textDocument/didChange":
        td = msg["params"]["textDocument"]
        uri = td["uri"]
        ver = td["version"]
        if ver == 2:
            # Stale pre-edit notification for version 1 arrives first!
            send_msg({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": {
                    "uri": uri,
                    "version": 1,
                    "diagnostics": [{
                        "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 3}},
                        "severity": 1,
                        "message": "stale v1 error",
                    }],
                },
            })
            # Confirmed empty diagnostics for version 2 arrive later!
            threading.Thread(target=delayed_publish, args=(uri, 2, [], 0.16), daemon=True).start()
    elif method == "shutdown":
        send_msg({"jsonrpc": "2.0", "id": msg["id"], "result": None})
    elif method == "exit":
        break
"#;
        std::fs::write(&script_path, script).unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();
        let launch =
            turbobook::lsp::LspLaunch::new(LspBackend::Ty, &script_path, Vec::<String>::new());
        let client = Arc::new(Mutex::new(SyncedLspClient::new(
            LspClient::start(&launch, dir.path()).unwrap(),
        )));

        // 1. Pre-cancelled background sync MUST NOT sync source or launch LSP!
        let pre_cancel = Arc::new(AtomicBool::new(true));
        let edit_gen = Arc::new(AtomicU64::new(1));
        let bad_cells = Arc::new(vec![("c1".into(), "bad".into())]);
        let bad_fp = fingerprint_cells(&bad_cells);
        let skipped = run_lsp_background_sync(
            LspBackend::Ty,
            None,
            dir.path().to_path_buf(),
            Some(Arc::clone(&client)),
            bad_fp,
            Some(Arc::clone(&bad_cells)),
            true,
            None,
            Duration::from_millis(200),
            pre_cancel,
            Arc::clone(&edit_gen),
            1,
        );
        assert!(skipped.is_none());
        assert_eq!(
            client.lock().unwrap().document_version(),
            0,
            "cancelled request must never call sync_cells"
        );

        // 1b. Superseded edit_generation MUST NOT call sync_cells with stale text!
        let stale_gen = Arc::new(AtomicU64::new(2));
        let stale_cells = Arc::new(vec![("c1".into(), "stale".into())]);
        let stale_fp = fingerprint_cells(&stale_cells);
        let superseded = run_lsp_background_sync(
            LspBackend::Ty,
            None,
            dir.path().to_path_buf(),
            Some(Arc::clone(&client)),
            stale_fp,
            Some(stale_cells),
            true,
            None,
            Duration::from_millis(200),
            Arc::new(AtomicBool::new(false)),
            stale_gen,
            1,
        )
        .unwrap();
        assert!(!superseded.synced_ok);
        assert_eq!(superseded.diag_status, DiagnosticsWaitOutcome::Cancelled);
        assert_eq!(
            client.lock().unwrap().document_version(),
            0,
            "stale edit_generation must skip sync_cells"
        );

        // 2. Sync v1 then v2: stale v1 notification arrives immediately, while v2 confirmed-empty
        // arrives after 160ms.
        let active_cancel = Arc::new(AtomicBool::new(false));
        {
            let mut guard = client.lock().unwrap();
            let v1_cells = vec![("c1".into(), "bad".into())];
            let v1_fp = fingerprint_cells(&v1_cells);
            guard.ensure_synced(v1_fp, &v1_cells).unwrap();
            assert_eq!(guard.document_version(), 1);
            let v2_cells = vec![("c1".into(), "x = 1".into())];
            let v2_fp = fingerprint_cells(&v2_cells);
            guard.ensure_synced(v2_fp, &v2_cells).unwrap();
            assert_eq!(guard.document_version(), 2);

            // Short timeout (60ms): stale v1 notification has arrived, yet version 2 is STILL pending -> Pending!
            let pending = wait_for_versioned_diagnostics(
                &guard.client,
                2,
                Duration::from_millis(60),
                &active_cancel,
                &edit_gen,
                1,
            );
            assert_eq!(
                pending,
                DiagnosticsWaitOutcome::Pending,
                "pre-edit v1 notification must NEVER satisfy post-edit v2 wait"
            );

            // Longer timeout (500ms): version 2 confirmed-empty diagnostics arrive -> Ready(empty)!
            let confirmed = wait_for_versioned_diagnostics(
                &guard.client,
                2,
                Duration::from_millis(500),
                &active_cancel,
                &edit_gen,
                1,
            );
            assert_eq!(
                confirmed,
                DiagnosticsWaitOutcome::Ready(HashMap::new()),
                "confirmed zero-error diagnostics for v2 must return Ready(empty)"
            );
            let _ = guard.shutdown();
        }
    }

    fn spawn_interactive_fake_lsp_client(root: &std::path::Path) -> Arc<Mutex<SyncedLspClient>> {
        use std::os::unix::fs::PermissionsExt as _;
        let script_path = root.join("interactive_lsp.py");
        // Fake LSP server tracking the exact latest synced text and answering hover/definition/
        // completion based on the currently synced shadow document contents.
        let script = r#"#!/usr/bin/env python3
import json, sys

current_uri = ""
current_text = ""

def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        k, _, v = line.decode("utf-8").partition(":")
        headers[k.strip().lower()] = v.strip()
    length = int(headers.get("content-length", "0"))
    body = sys.stdin.buffer.read(length)
    return json.loads(body.decode("utf-8"))

def send_msg(obj):
    raw = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(raw)}\r\n\r\n".encode("ascii") + raw)
    sys.stdout.buffer.flush()

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    if method == "initialize":
        send_msg({"jsonrpc": "2.0", "id": msg["id"], "result": {"capabilities": {"hoverProvider": True, "definitionProvider": True, "completionProvider": {}}}})
    elif method == "textDocument/didOpen":
        td = msg["params"]["textDocument"]
        current_uri = td["uri"]
        current_text = td["text"]
    elif method == "textDocument/didChange":
        current_uri = msg["params"]["textDocument"]["uri"]
        current_text = msg["params"]["contentChanges"][-1]["text"]
    elif method == "textDocument/hover":
        label = "doc_b" if "doc_b" in current_text else "doc_a"
        send_msg({"jsonrpc": "2.0", "id": msg["id"], "result": {"contents": {"kind": "markdown", "value": f"hover:{label}"}}})
    elif method == "textDocument/definition":
        # Shadow line 0 is `# %% cell:cell`, line 1 is cell line 0, line 2 is cell line 1.
        target_line = 2 if "doc_b" in current_text else 1
        send_msg({
            "jsonrpc": "2.0",
            "id": msg["id"],
            "result": {
                "uri": current_uri,
                "range": {
                    "start": {"line": target_line, "character": 0},
                    "end": {"line": target_line, "character": 3},
                },
            },
        })
    elif method == "textDocument/completion":
        label = "sym_b" if "doc_b" in current_text else "sym_a"
        send_msg({"jsonrpc": "2.0", "id": msg["id"], "result": [{"label": label}]})
    elif method == "shutdown":
        send_msg({"jsonrpc": "2.0", "id": msg["id"], "result": None})
    elif method == "exit":
        break
"#;
        std::fs::write(&script_path, script).unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();
        let launch =
            turbobook::lsp::LspLaunch::new(LspBackend::Ty, &script_path, Vec::<String>::new());
        Arc::new(Mutex::new(SyncedLspClient::new(
            LspClient::start(&launch, root).unwrap(),
        )))
    }

    #[gpui_kit::test]
    fn lsp_query_during_diag_wait_does_zero_rescan_or_resend(cx: &mut gpui_kit::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.receive(
                crate::notebook::tests::state(1, "doc_a = 1\nline2 = 2"),
                w,
                cx,
            );
            book.enter_now("cell", false, false, w, cx);
            book
        });
        cx.run_until_parked();

        let client = spawn_interactive_fake_lsp_client(dir.path());
        window
            .update(cx, |book, w, cx| {
                book.lsp.force_connected_for_test = true;
                book.sync_lsp_preferences(cx);
                book.install_lsp_client(Arc::clone(&client), cx);
                let config_gen = book.lsp.config_generation;

                // Initial sync writes doc A (v1) to server and finishes Pending.
                let prep = book.prepare_debounced_lsp_sync(config_gen, cx).unwrap();
                let fp_a = prep.fp;
                let cells_a = prep.cells.clone().unwrap();
                {
                    let mut guard = client.lock().unwrap();
                    let (ver, did_sync) = guard.ensure_synced(fp_a, &cells_a).unwrap();
                    assert_eq!(ver, 1);
                    assert!(did_sync);
                }
                book.finish_lsp_sync_result(
                    config_gen,
                    prep.edit_generation,
                    fp_a,
                    Some(LspSyncOutcome {
                        client: Arc::clone(&client),
                        synced_ok: true,
                        doc_version: 1,
                        diag_status: DiagnosticsWaitOutcome::Pending,
                    }),
                    w,
                    cx,
                );

                // Start a diagnostic-only retry wait: WaitingDiagnostics (not SyncingDocument).
                book.lsp.diag_poll_task.take();
                let retry_prep = book.prepare_debounced_lsp_sync(config_gen, cx).unwrap();
                assert!(!retry_prep.needs_sync);
                assert!(!book.lsp.state.doc_write_in_flight());
                assert!(book.lsp.state.background_sync_in_flight());

                let collects_before = book.lsp.shadow_collect_count.get();
                // Interactive query (hover / completion / definition) during 400ms diagnostic wait:
                // must reuse cached (edit_generation, fingerprint, cells) with ZERO cell rescan
                // and ZERO redundant didChange!
                let snap = book.current_lsp_fingerprint(cx);
                assert_eq!(snap.fingerprint, fp_a);
                assert_eq!(
                    book.lsp.shadow_collect_count.get(),
                    collects_before,
                    "query during diagnostic wait must reuse cached snapshot with zero cell rescan"
                );

                let (hover, ver_h) = run_locked_lsp_query(
                    &client,
                    snap.fingerprint,
                    &snap.cells,
                    || false,
                    |lsp| lsp.hover("cell", 0, 0).ok().flatten(),
                    None,
                );
                assert_eq!(hover.as_deref(), Some("hover:doc_a"));
                assert_eq!(
                    ver_h, None,
                    "hover during diag wait must not resend didChange"
                );

                let (items, ver_c) = run_locked_lsp_query(
                    &client,
                    snap.fingerprint,
                    &snap.cells,
                    || false,
                    |lsp| lsp.complete("cell", 0, 0).unwrap_or_default(),
                    Vec::new(),
                );
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].label, "sym_a");
                assert_eq!(
                    ver_c, None,
                    "completion during diag wait must not resend didChange"
                );

                let (loc, ver_d) = run_locked_lsp_query(
                    &client,
                    snap.fingerprint,
                    &snap.cells,
                    || false,
                    |lsp| lsp.definition("cell", 0, 0).ok().flatten(),
                    None,
                );
                assert_eq!(
                    loc,
                    Some(LspLocation::Cell {
                        cell_id: "cell".into(),
                        line: 0,
                        col: 0,
                    })
                );
                assert_eq!(
                    ver_d, None,
                    "definition during diag wait must not resend didChange"
                );
                assert_eq!(
                    client.lock().unwrap().document_version(),
                    1,
                    "unchanged queries during diag wait must perform zero resends"
                );
                assert_eq!(book.lsp.shadow_collect_count.get(), collects_before);
            })
            .unwrap();
        let _ = client.lock().unwrap().shutdown();
    }

    #[gpui_kit::test]
    fn lsp_locked_client_syncs_under_lock_on_a_b_hover_undo_a_definition(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.receive(
                crate::notebook::tests::state(1, "doc_a = 1\nline2 = 2"),
                w,
                cx,
            );
            book.enter_now("cell", false, false, w, cx);
            book
        });
        cx.run_until_parked();

        let client = spawn_interactive_fake_lsp_client(dir.path());
        window
            .update(cx, |book, w, cx| {
                book.lsp.force_connected_for_test = true;
                book.sync_lsp_preferences(cx);
                book.install_lsp_client(Arc::clone(&client), cx);
                let config_gen = book.lsp.config_generation;

                // 1. Sync doc A (v1) on both LspManager and locked SyncedLspClient.
                let snap_a = book.current_lsp_fingerprint(cx);
                {
                    let mut guard = client.lock().unwrap();
                    let (ver, did_sync) = guard
                        .ensure_synced(snap_a.fingerprint, &snap_a.cells)
                        .unwrap();
                    assert_eq!(ver, 1);
                    assert!(did_sync);
                }
                book.finish_lsp_sync_result(
                    config_gen,
                    snap_a.edit_generation,
                    snap_a.fingerprint,
                    Some(LspSyncOutcome {
                        client: Arc::clone(&client),
                        synced_ok: true,
                        doc_version: 1,
                        diag_status: DiagnosticsWaitOutcome::Ready(HashMap::new()),
                    }),
                    w,
                    cx,
                );
                assert_eq!(book.lsp.document_fingerprint, snap_a.fingerprint);

                // 2. User edits A -> B and triggers Hover on B. Hover's background task acquires
                // the lock and syncs doc B (v2) onto the server BEFORE returning to the UI thread!
                book.fields["cell"]
                    .input
                    .update(cx, |i, cx| i.set_value("doc_b = 1\nline2 = 2", w, cx));
                book.schedule_lsp_sync(w, cx);
                let snap_b = book.current_lsp_fingerprint(cx);
                assert_ne!(snap_b.fingerprint, snap_a.fingerprint);

                let (hover_b, ver_b) = run_locked_lsp_query(
                    &client,
                    snap_b.fingerprint,
                    &snap_b.cells,
                    || false,
                    |lsp| lsp.hover("cell", 0, 0).ok().flatten(),
                    None,
                );
                assert_eq!(hover_b.as_deref(), Some("hover:doc_b"));
                assert_eq!(ver_b, Some(2));
                // Notice UI thread's `book.lsp.document_fingerprint` has NOT seen Hover's reply yet!
                assert_eq!(book.lsp.document_fingerprint, snap_a.fingerprint);
                assert_eq!(
                    client.lock().unwrap().synced_fingerprint,
                    snap_b.fingerprint
                );
                assert_eq!(client.lock().unwrap().synced_doc_version, Some(2));

                // 3. Before Hover's UI callback lands, user undoes B -> A and triggers Go to Definition!
                book.fields["cell"]
                    .input
                    .update(cx, |i, cx| i.set_value("doc_a = 1\nline2 = 2", w, cx));
                book.schedule_lsp_sync(w, cx);
                let snap_a2 = book.current_lsp_fingerprint(cx);
                assert_eq!(snap_a2.fingerprint, snap_a.fingerprint);
                // UI-thread fingerprint looks matching (`fp_a == fp_a`), yet locked client holds `fp_b`!
                assert_eq!(book.lsp.document_fingerprint, snap_a2.fingerprint);

                // Under the lock, `run_locked_lsp_query` MUST detect `guard.synced_fingerprint (fp_b) != fp_a`,
                // synchronize doc A (v3) first, and return doc A's definition (line 0, NOT stale line 1)!
                let (def_a, ver_a) = run_locked_lsp_query(
                    &client,
                    snap_a2.fingerprint,
                    &snap_a2.cells,
                    || false,
                    |lsp| lsp.definition("cell", 0, 0).ok().flatten(),
                    None,
                );
                assert_eq!(
                    ver_a,
                    Some(3),
                    "definition must resync doc A under the lock"
                );
                assert_eq!(
                    def_a,
                    Some(LspLocation::Cell {
                        cell_id: "cell".into(),
                        line: 0,
                        col: 0,
                    }),
                    "definition must read freshly synced doc A (line 0), not stale doc B (line 1)"
                );
                assert_eq!(
                    client.lock().unwrap().synced_fingerprint,
                    snap_a.fingerprint
                );
                assert_eq!(client.lock().unwrap().synced_doc_version, Some(3));
            })
            .unwrap();
        let _ = client.lock().unwrap().shutdown();
    }

    #[gpui_kit::test]
    fn lsp_query_first_sync_performs_one_initial_wait_plus_eight_full_retries(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.receive(
                crate::notebook::tests::state(1, "x = silent_query_first"),
                w,
                cx,
            );
            book.enter_now("cell", false, false, w, cx);
            book
        });
        cx.run_until_parked();

        let client = spawn_fake_lsp_client(dir.path());
        window
            .update(cx, |book, w, cx| {
                book.lsp.force_connected_for_test = true;
                book.sync_lsp_preferences(cx);
                let config_gen = book.lsp.config_generation;
                let snap = book.current_lsp_fingerprint(cx);

                // Query-first sync (hover/completion/definition) starts LSP and syncs v1 WITHOUT
                // having performed any diagnostic wait yet!
                let fresh = book.finish_lsp_query_sync(
                    config_gen,
                    snap.edit_generation,
                    snap.fingerprint,
                    true,
                    true,
                    Some(Arc::clone(&client)),
                    Some(1),
                    w,
                    cx,
                );
                assert!(fresh);
                assert_eq!(book.lsp.synced_doc_version, Some(1));
                assert_eq!(book.lsp.initial_diag_wait_done_for_version, None);
                assert_eq!(book.lsp.pending_diag_polls, 0);
                assert!(book.lsp.diag_poll_task.is_some());

                // Wait #0 (initial diagnostic wait): MUST NOT increment `pending_diag_polls`!
                book.lsp.diag_poll_task.take();
                let initial_wait = book
                    .prepare_debounced_lsp_sync(config_gen, cx)
                    .expect("initial diagnostic wait after query-first sync must run");
                assert!(!initial_wait.needs_sync);
                assert!(!book.lsp.state.doc_write_in_flight());
                assert!(book.lsp.state.background_sync_in_flight());
                assert_eq!(
                    book.lsp.pending_diag_polls, 0,
                    "initial diagnostic wait must not consume retry #1"
                );
                book.finish_lsp_sync_result(
                    config_gen,
                    snap.edit_generation,
                    snap.fingerprint,
                    Some(LspSyncOutcome {
                        client: Arc::clone(&client),
                        synced_ok: true,
                        doc_version: 1,
                        diag_status: DiagnosticsWaitOutcome::Pending,
                    }),
                    w,
                    cx,
                );
                assert_eq!(book.lsp.initial_diag_wait_done_for_version, Some(1));
                assert_eq!(book.lsp.pending_diag_polls, 0);
                assert!(book.lsp.diag_poll_task.is_some());

                // Retries 1..=8: all 8 full retries must execute, then stop with NO 9th timer!
                for expected_retry in 1..=MAX_DIAG_POLL_RETRIES {
                    book.lsp.diag_poll_task.take();
                    let retry = book
                        .prepare_debounced_lsp_sync(config_gen, cx)
                        .expect("query-first sync must get all 8 full retries after initial wait");
                    assert!(!retry.needs_sync);
                    assert_eq!(book.lsp.pending_diag_polls, expected_retry);
                    book.finish_lsp_sync_result(
                        config_gen,
                        snap.edit_generation,
                        snap.fingerprint,
                        Some(LspSyncOutcome {
                            client: Arc::clone(&client),
                            synced_ok: true,
                            doc_version: 1,
                            diag_status: DiagnosticsWaitOutcome::Pending,
                        }),
                        w,
                        cx,
                    );
                    if expected_retry < MAX_DIAG_POLL_RETRIES {
                        assert!(book.lsp.diag_poll_task.is_some());
                    } else {
                        assert!(book.lsp.diag_poll_task.is_none());
                    }
                }
                assert!(book.prepare_debounced_lsp_sync(config_gen, cx).is_none());
                assert_eq!(book.lsp.pending_diag_polls, MAX_DIAG_POLL_RETRIES);
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn recovered_draft_bumps_edit_generations_invalidates_lsp_cache_and_schedules_sync(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(None, cx);
            let mut snap = crate::notebook::tests::state(1, "x = old_broken");
            snap.recovered_drafts = vec![turbobook::protocol::Draft {
                cell: Some("cell".into()),
                base_revision: Some(1),
                base: "x = old_broken".into(),
                source: "x = recovered_ok".into(),
            }];
            book.receive(snap, w, cx);
            book.enter_now("cell", false, false, w, cx);
            book
        });
        cx.run_until_parked();

        let client = spawn_fake_lsp_client(dir.path());
        window
            .update(cx, |book, w, cx| {
                book.lsp.force_connected_for_test = true;
                book.sync_lsp_preferences(cx);
                book.install_lsp_client(Arc::clone(&client), cx);
                let config_gen = book.lsp.config_generation;

                let old_snap = book.current_lsp_fingerprint(cx);
                let old_field_gen = book.fields["cell"].edit_generation;
                let old_lsp_gen = book.lsp.edit_generation;
                let mut old_diags = HashMap::new();
                old_diags.insert(
                    "cell".into(),
                    vec![LspDiagnostic {
                        line: 0,
                        col: 4,
                        end_line: 0,
                        end_col: 14,
                        severity: LspSeverity::Error,
                        code: None,
                        source: Some("ty".into()),
                        message: "Undefined `old_broken`".into(),
                    }],
                );
                book.finish_lsp_sync_result(
                    config_gen,
                    old_snap.edit_generation,
                    old_snap.fingerprint,
                    Some(LspSyncOutcome {
                        client: Arc::clone(&client),
                        synced_ok: true,
                        doc_version: 1,
                        diag_status: DiagnosticsWaitOutcome::Ready(old_diags),
                    }),
                    w,
                    cx,
                );
                assert_eq!(book.lsp.diagnostics.get("cell").map(Vec::len), Some(1));
                assert!(book.lsp.cached_document.is_some());

                // Open recovered draft (which replaces source via `set_value`, emitting no `InputEvent::Change`).
                let draft = book.state.as_ref().unwrap().recovered_drafts[0].clone();
                book.open_recovered_draft(draft, w, cx);

                assert_eq!(
                    book.fields["cell"].input.read(cx).value(),
                    "x = recovered_ok"
                );
                assert_ne!(
                    book.fields["cell"].edit_generation, old_field_gen,
                    "recovery must bump field.edit_generation"
                );
                assert_ne!(
                    book.lsp.edit_generation, old_lsp_gen,
                    "recovery must bump lsp.edit_generation"
                );
                assert!(
                    book.lsp.cached_document.is_none(),
                    "recovery must invalidate cached LSP fingerprint snapshot"
                );
                assert!(
                    book.lsp.diagnostics.is_empty(),
                    "recovery must clear stale pre-recovery diagnostics immediately"
                );
                assert!(
                    book.lsp.debounce_task.is_some(),
                    "recovery must schedule LSP synchronization immediately"
                );

                // Subsequent LSP sync MUST compute the new fingerprint and send recovered source!
                let new_snap = book.current_lsp_fingerprint(cx);
                assert_ne!(new_snap.fingerprint, old_snap.fingerprint);
                assert_eq!(new_snap.cells[0].1, "x = recovered_ok");
                let prep = book
                    .prepare_debounced_lsp_sync(config_gen, cx)
                    .expect("LSP sync must proceed for recovered edits");
                assert!(prep.needs_sync);
                assert_eq!(prep.fp, new_snap.fingerprint);
            })
            .unwrap();
    }

    #[test]
    fn external_definition_open_guard_blocks_executables_flags_and_dirs() {
        use std::path::Path;
        assert!(is_safe_external_definition_path(Path::new(
            "/usr/local/lib/python3.12/site-packages/pkg/mod.py"
        )));
        assert!(is_safe_external_definition_path(Path::new(
            "/Applications/Xcode.app/Contents/Developer/Library/Frameworks/Python3.framework/os.pyi"
        )));

        for blocked in [
            "/tmp/evil.command",
            "/tmp/Evil.COMMAND",
            "/Applications/Evil.app",
            "/tmp/run.sh",
            "/tmp/script.tool",
            "/tmp/link.webloc",
            "-a",
            "relative/mod.py",
            "/tmp/bad\n.py",
        ] {
            assert!(
                !is_safe_external_definition_path(Path::new(blocked)),
                "expected external open guard to reject {blocked:?}"
            );
        }

        let dir = tempfile::tempdir().unwrap();
        assert!(!is_safe_external_definition_path(dir.path()));
    }
}
