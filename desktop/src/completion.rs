use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    hash::{Hash as _, Hasher as _},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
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

struct LspSyncOutcome {
    client: Arc<Mutex<LspClient>>,
    synced_ok: bool,
    doc_version: i32,
    diagnostics: Option<HashMap<String, Vec<LspDiagnostic>>>,
}

#[derive(Clone, Debug)]
struct CachedDiagnostics {
    fingerprint: u64,
    doc_version: i32,
    diagnostics: HashMap<String, Vec<LspDiagnostic>>,
}

#[derive(Default)]
pub(crate) struct LspManager {
    client: Option<Arc<Mutex<LspClient>>>,
    backend: LspBackend,
    python: Option<PathBuf>,
    config_generation: u64,
    cancel: Arc<AtomicBool>,
    edit_generation: u64,
    start_attempted: bool,
    starting: bool,
    sync_pending: bool,
    document_fingerprint: u64,
    synced_doc_version: Option<i32>,
    diagnostics_fingerprint: u64,
    synced_fingerprint: u64,
    polling_fingerprint: u64,
    cached_diagnostics: Option<CachedDiagnostics>,
    pub diagnostics: HashMap<String, Vec<LspDiagnostic>>,
    pending_diag_polls: u8,
    sync_task: Option<Task<()>>,
    pub popover: Option<CompletionPopoverState>,
    pub hover: Option<HoverPopupState>,
    pub pending_go: bool,
    completion_seq: u64,
    #[cfg(test)]
    shadow_collect_count: std::cell::Cell<usize>,
    #[cfg(test)]
    force_connected_for_test: bool,
}

fn shutdown_client_in_bg(client: Arc<Mutex<LspClient>>, cx: &App) {
    cx.background_spawn(async move {
        if let Ok(mut guard) = client.lock() {
            let _ = guard.shutdown();
        }
    })
    .detach();
}

/// Wait for `publishDiagnostics` matching `expected_doc_version`, distinguishing
/// `None` (still pending or cancelled) from `Some(empty)` (confirmed zero errors).
fn wait_for_versioned_diagnostics(
    client: &LspClient,
    expected_doc_version: i32,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Option<HashMap<String, Vec<LspDiagnostic>>> {
    // INTEGRATOR_WIRE: optionally switch inner condvar wait to
    // `client.wait_for_current_version_diagnostics` once `w4-core` lands it,
    // preserving cancellation checks between bounded slices.
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        if client.document_version() != expected_doc_version {
            return None;
        }
        if let Some(diags) = client.diagnostics_for_current_version() {
            return Some(diags);
        }
        let remaining = deadline.checked_duration_since(Instant::now())?;
        let step = remaining.min(Duration::from_millis(50));
        let next_ver = client.diagnostics_version().saturating_add(1);
        let _ = client.wait_for_diagnostics(next_ver, step);
    }
}

impl LspManager {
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
        self.sync_task.take();
        if let Some(client) = self.client.take() {
            shutdown_client_in_bg(client, cx);
        }
        self.start_attempted = false;
        self.starting = false;
        self.sync_pending = false;
        self.document_fingerprint = 0;
        self.synced_doc_version = None;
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
                || self.lsp.client.is_some()
                || self.lsp.starting
                || self.lsp.sync_task.is_some()
                || !self.lsp.diagnostics.is_empty()
                || self.lsp.hover.is_some()
            {
                self.lsp.shutdown(cx);
                self.lsp.backend = LspBackend::Off;
                return true;
            }
            self.lsp.backend = LspBackend::Off;
            return false;
        }
        if self.lsp.backend != desired || (python.is_some() && self.lsp.python != python) {
            self.lsp.shutdown(cx);
            self.lsp.backend = desired;
            self.lsp.python = python;
            return true;
        }
        false
    }

    fn install_lsp_client(&mut self, client: Arc<Mutex<LspClient>>, cx: &App) {
        if let Some(old) = self.lsp.client.replace(client)
            && !Arc::ptr_eq(&old, self.lsp.client.as_ref().unwrap())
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

    pub(crate) fn schedule_lsp_sync(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.sync_lsp_preferences(cx) {
            cx.notify();
        }
        if self.lsp.backend == LspBackend::Off || !self.lsp_connected() {
            return;
        }
        if self.lsp.client.is_none() && self.lsp.start_attempted && !self.lsp.starting {
            // Startup already failed for this config generation; skip all keystroke work.
            return;
        }
        // Lightweight per-keystroke invalidation: bump edit_generation and clear obsolete
        // displayed diagnostics without copying or hashing any Python cells.
        self.lsp.edit_generation = self.lsp.edit_generation.wrapping_add(1);
        if self.lsp.invalidate_diagnostics() {
            cx.notify();
        }
        self.schedule_lsp_sync_with_delay(Duration::from_millis(350), window, cx);
    }

    #[allow(clippy::type_complexity)]
    fn prepare_debounced_lsp_sync(
        &mut self,
        config_gen: u64,
        cx: &mut Context<Self>,
    ) -> Option<(
        Vec<(String, String)>,
        u64,
        Option<Arc<Mutex<LspClient>>>,
        bool,
        Option<i32>,
        PathBuf,
        Option<PathBuf>,
        Arc<AtomicBool>,
    )> {
        if self.sync_lsp_preferences(cx) {
            cx.notify();
        }
        if self.lsp.config_generation != config_gen
            || self.lsp.backend == LspBackend::Off
            || !self.lsp_connected()
        {
            return None;
        }
        if self.lsp.client.is_none() {
            if self.lsp.starting {
                self.lsp.sync_pending = true;
                return None;
            }
            if self.lsp.start_attempted {
                return None;
            }
        }
        let cells = self.collect_python_shadow_cells(cx);
        if cells.is_empty() {
            self.lsp.cached_diagnostics = None;
            self.lsp.pending_diag_polls = 0;
            self.lsp.polling_fingerprint = 0;
            if self.lsp.invalidate_diagnostics() {
                cx.notify();
            }
            return None;
        }
        let fp = fingerprint_cells(&cells);

        // Quick edit+undo reuse: if the debounced content hash matches the already-synced
        // document version and we retained diagnostics for it, restore them immediately
        // instead of polling endlessly with no didChange.
        if self.lsp.client.is_some()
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

        let existing_client = self.lsp.client.clone();
        let needs_sync = existing_client.is_none() || self.lsp.document_fingerprint != fp;
        if !needs_sync
            && self.lsp.polling_fingerprint == fp
            && self.lsp.pending_diag_polls >= MAX_DIAG_POLL_RETRIES
        {
            // Silent server already reached the retry limit for this exact document.
            return None;
        }
        if self.lsp.diagnostics_fingerprint != fp && self.lsp.invalidate_diagnostics() {
            cx.notify();
        }
        if needs_sync || self.lsp.polling_fingerprint != fp {
            self.lsp.pending_diag_polls = 0;
            self.lsp.polling_fingerprint = fp;
        }
        if needs_sync {
            self.lsp.cached_diagnostics = None;
        }
        if existing_client.is_none() {
            self.lsp.starting = true;
        }
        self.lsp.sync_pending = false;
        Some((
            cells,
            fp,
            existing_client,
            needs_sync,
            self.lsp.synced_doc_version,
            self.lsp_root_dir(cx),
            self.lsp.python.clone(),
            Arc::clone(&self.lsp.cancel),
        ))
    }

    fn finish_lsp_sync_result(
        &mut self,
        config_gen: u64,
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
        self.lsp.starting = false;
        self.lsp.start_attempted = true;
        let Some(LspSyncOutcome {
            client,
            synced_ok,
            doc_version,
            diagnostics: diags,
        }) = result
        else {
            self.lsp.sync_pending = false;
            return;
        };
        self.install_lsp_client(client, cx);
        if synced_ok {
            self.lsp.document_fingerprint = fp;
            self.lsp.synced_doc_version = Some(doc_version);
            if let Some(ref resolved_diags) = diags {
                self.lsp.cached_diagnostics = Some(CachedDiagnostics {
                    fingerprint: fp,
                    doc_version,
                    diagnostics: resolved_diags.clone(),
                });
            }
        }
        let current_fp = fingerprint_cells(&self.collect_python_shadow_cells(cx));
        if current_fp != fp {
            if self.lsp.invalidate_diagnostics() {
                cx.notify();
            }
            self.schedule_lsp_sync(window, cx);
            return;
        }
        if synced_ok {
            if let Some(diags) = diags {
                self.lsp.diagnostics_fingerprint = fp;
                self.lsp.synced_fingerprint = fp;
                self.lsp.polling_fingerprint = fp;
                self.lsp.pending_diag_polls = 0;
                if self.lsp.diagnostics != diags {
                    self.lsp.diagnostics = diags;
                    cx.notify();
                }
            } else {
                // Timed out waiting for version-matched diagnostics: suppress any pre-edit
                // diagnostics and retry up to MAX_DIAG_POLL_RETRIES for this document.
                if !self.lsp.diagnostics.is_empty() {
                    self.lsp.diagnostics.clear();
                    cx.notify();
                }
                if self.lsp.polling_fingerprint != fp {
                    self.lsp.polling_fingerprint = fp;
                    self.lsp.pending_diag_polls = 0;
                }
                if self.lsp.pending_diag_polls < MAX_DIAG_POLL_RETRIES {
                    self.lsp.pending_diag_polls += 1;
                    self.schedule_lsp_sync_with_delay(Duration::from_millis(250), window, cx);
                }
            }
        }
        if std::mem::take(&mut self.lsp.sync_pending) {
            self.schedule_lsp_sync(window, cx);
        }
    }

    fn schedule_lsp_sync_with_delay(
        &mut self,
        delay: Duration,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.sync_lsp_preferences(cx) {
            cx.notify();
        }
        let backend = self.lsp.backend;
        if backend == LspBackend::Off || !self.lsp_connected() {
            return;
        }
        if self.lsp.client.is_none() {
            if self.lsp.starting {
                // Retain edits made while the language server is starting so we resync once ready.
                self.lsp.sync_pending = true;
                return;
            }
            if self.lsp.start_attempted {
                // Startup already failed for this config generation; skip scanning cells on edits.
                return;
            }
        }
        let config_gen = self.lsp.config_generation;
        let timer = cx.background_executor().timer(delay);
        let bg = cx.background_executor().clone();
        self.lsp.sync_task = Some(cx.spawn_in(window, async move |weak, cx| {
            timer.await;
            let Ok(Some((
                cells,
                fp,
                existing_client,
                needs_sync,
                expected_doc_version,
                root_dir,
                python,
                cancel,
            ))) = weak.update_in(cx, |this, _, cx| {
                this.prepare_debounced_lsp_sync(config_gen, cx)
            })
            else {
                return;
            };
            let result = bg
                .spawn(async move {
                    run_lsp_background_sync(
                        backend,
                        python,
                        root_dir,
                        existing_client,
                        cells,
                        needs_sync,
                        expected_doc_version,
                        Duration::from_millis(400),
                        cancel,
                    )
                })
                .await;
            let _ = weak.update_in(cx, |this, window, cx| {
                this.finish_lsp_sync_result(config_gen, fp, result, window, cx);
            });
        }));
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
        let lsp_client = self.lsp.client.clone();
        let shadow_cells = if backend != LspBackend::Off {
            self.collect_python_shadow_cells(cx)
        } else {
            Vec::new()
        };
        let will_start_lsp = backend != LspBackend::Off
            && !shadow_cells.is_empty()
            && lsp_client.is_none()
            && !self.lsp.start_attempted
            && !self.lsp.starting;
        if will_start_lsp {
            self.lsp.starting = true;
        }
        let start_attempted = !will_start_lsp;
        let python = self.lsp.python.clone();
        let root_dir = self.lsp_root_dir(cx);
        let shadow_fp = fingerprint_cells(&shadow_cells);
        let prev_fp = self.lsp.document_fingerprint;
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

            let mut started_client = None;
            let mut synced_doc_version = None;
            let lsp_items = if backend != LspBackend::Off
                && !shadow_cells.is_empty()
                && !cancel.load(Ordering::Acquire)
            {
                let active_lsp = match lsp_client {
                    Some(c) => Some(c),
                    None if !start_attempted => discover_lsp(backend, python.as_deref())
                        .filter(|_| !cancel.load(Ordering::Acquire))
                        .and_then(|launch| LspClient::start(&launch, &root_dir).ok())
                        .and_then(|mut c| {
                            if cancel.load(Ordering::Acquire) {
                                let _ = c.shutdown();
                                return None;
                            }
                            let arc = Arc::new(Mutex::new(c));
                            started_client = Some(Arc::clone(&arc));
                            Some(arc)
                        }),
                    None => None,
                };
                if let Some(client) = active_lsp
                    && !cancel.load(Ordering::Acquire)
                {
                    if let Ok(mut guard) = client.lock() {
                        if cancel.load(Ordering::Acquire) {
                            Vec::new()
                        } else {
                            if (prev_fp != shadow_fp || started_client.is_some())
                                && guard.sync_cells(shadow_cells).is_ok()
                            {
                                synced_doc_version = Some(guard.document_version());
                            }
                            if cancel.load(Ordering::Acquire) {
                                Vec::new()
                            } else {
                                guard.complete(&cell_id_bg, line, col).unwrap_or_default()
                            }
                        }
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };

            let merged = merge_and_dedup(runtime_items.clone(), lsp_items, &prefix_bg);
            let runtime_only = merge_and_dedup(runtime_items, Vec::new(), &prefix_bg);
            (
                merged,
                runtime_only,
                started_client,
                shadow_fp,
                synced_doc_version,
            )
        });

        cx.spawn_in(window, async move |weak, cx| {
            let (merged, runtime_only, started_client, fp, synced_doc_version) = task.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                this.sync_lsp_preferences(cx);
                let config_valid =
                    this.lsp.config_generation == config_gen && this.lsp.backend != LspBackend::Off;
                if config_valid {
                    if will_start_lsp {
                        this.lsp.starting = false;
                        this.lsp.start_attempted = true;
                    }
                    if let Some(client) = started_client {
                        this.install_lsp_client(client, cx);
                        this.lsp.start_attempted = true;
                        this.lsp.document_fingerprint = fp;
                        if let Some(ver) = synced_doc_version {
                            this.lsp.synced_doc_version = Some(ver);
                            this.lsp.cached_diagnostics = None;
                        }
                        if std::mem::take(&mut this.lsp.sync_pending) {
                            this.schedule_lsp_sync(window, cx);
                        }
                    } else if this.lsp.client.is_some() && synced_doc_version.is_some() {
                        this.lsp.document_fingerprint = fp;
                        this.lsp.synced_doc_version = synced_doc_version;
                        this.lsp.cached_diagnostics = None;
                    }
                } else if let Some(client) = started_client {
                    shutdown_client_in_bg(client, cx);
                }
                let Some(popover) = this.lsp.popover.as_mut() else {
                    return;
                };
                if popover.request_seq != seq {
                    return;
                }
                let items = if config_valid { merged } else { runtime_only };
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
        let shadow_cells = self.collect_python_shadow_cells(cx);
        let shadow_fp = fingerprint_cells(&shadow_cells);
        let prev_fp = self.lsp.document_fingerprint;
        let config_gen = self.lsp.config_generation;
        let cancel = Arc::clone(&self.lsp.cancel);
        let lsp_client = self.lsp.client.clone();
        let allow_start = lsp_client.is_none() && !self.lsp.starting && !self.lsp.start_attempted;
        if allow_start {
            self.lsp.starting = true;
        }
        let python = self.lsp.python.clone();
        let root_dir = self.lsp_root_dir(cx);
        let cell_id_bg = cell_id.clone();

        let task = cx.background_spawn(async move {
            if cancel.load(Ordering::Acquire) {
                return None;
            }
            let mut started_client = None;
            let client = match lsp_client {
                Some(c) => c,
                None if allow_start => {
                    let launch = discover_lsp(backend, python.as_deref())?;
                    if cancel.load(Ordering::Acquire) {
                        return None;
                    }
                    let mut started = LspClient::start(&launch, &root_dir).ok()?;
                    if cancel.load(Ordering::Acquire) {
                        let _ = started.shutdown();
                        return None;
                    }
                    let arc = Arc::new(Mutex::new(started));
                    started_client = Some(Arc::clone(&arc));
                    arc
                }
                None => return None,
            };
            let (hover, synced_doc_version) = {
                if cancel.load(Ordering::Acquire) {
                    return None;
                }
                let mut guard = client.lock().ok()?;
                if cancel.load(Ordering::Acquire) {
                    return None;
                }
                let mut synced_doc_version = None;
                if (prev_fp != shadow_fp || started_client.is_some())
                    && guard.sync_cells(shadow_cells).is_ok()
                {
                    synced_doc_version = Some(guard.document_version());
                }
                if cancel.load(Ordering::Acquire) {
                    return None;
                }
                (
                    guard.hover(&cell_id_bg, line, col).ok().flatten(),
                    synced_doc_version,
                )
            };
            Some((hover, started_client, shadow_fp, synced_doc_version))
        });

        cx.spawn_in(window, async move |weak, cx| {
            let result = task.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                let prefs_changed = this.sync_lsp_preferences(cx);
                if this.lsp.config_generation != config_gen || this.lsp.backend == LspBackend::Off {
                    if let Some((_, Some(client), _, _)) = result {
                        shutdown_client_in_bg(client, cx);
                    }
                    if prefs_changed {
                        cx.notify();
                    }
                    return;
                }
                if allow_start {
                    this.lsp.starting = false;
                    this.lsp.start_attempted = true;
                }
                if let Some((hover, started_client, fp, synced_doc_version)) = result {
                    if let Some(client) = started_client {
                        this.install_lsp_client(client, cx);
                        this.lsp.document_fingerprint = fp;
                        if let Some(ver) = synced_doc_version {
                            this.lsp.synced_doc_version = Some(ver);
                            this.lsp.cached_diagnostics = None;
                        }
                        if std::mem::take(&mut this.lsp.sync_pending) {
                            this.schedule_lsp_sync(window, cx);
                        }
                    } else if this.lsp.client.is_some() && synced_doc_version.is_some() {
                        this.lsp.document_fingerprint = fp;
                        this.lsp.synced_doc_version = synced_doc_version;
                        this.lsp.cached_diagnostics = None;
                    }
                    this.lsp.hover = hover
                        .filter(|content| !content.trim().is_empty())
                        .map(|content| HoverPopupState { cell_id, content });
                    cx.notify();
                }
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
        let shadow_cells = self.collect_python_shadow_cells(cx);
        let shadow_fp = fingerprint_cells(&shadow_cells);
        let prev_fp = self.lsp.document_fingerprint;
        let config_gen = self.lsp.config_generation;
        let cancel = Arc::clone(&self.lsp.cancel);
        let lsp_client = self.lsp.client.clone();
        let allow_start = lsp_client.is_none() && !self.lsp.starting && !self.lsp.start_attempted;
        if allow_start {
            self.lsp.starting = true;
        }
        let python = self.lsp.python.clone();
        let root_dir = self.lsp_root_dir(cx);
        let cell_id_bg = cell_id.clone();

        let task = cx.background_spawn(async move {
            if cancel.load(Ordering::Acquire) {
                return None;
            }
            let mut started_client = None;
            let client = match lsp_client {
                Some(c) => c,
                None if allow_start => {
                    let launch = discover_lsp(backend, python.as_deref())?;
                    if cancel.load(Ordering::Acquire) {
                        return None;
                    }
                    let mut started = LspClient::start(&launch, &root_dir).ok()?;
                    if cancel.load(Ordering::Acquire) {
                        let _ = started.shutdown();
                        return None;
                    }
                    let arc = Arc::new(Mutex::new(started));
                    started_client = Some(Arc::clone(&arc));
                    arc
                }
                None => return None,
            };
            let (location, synced_doc_version) = {
                if cancel.load(Ordering::Acquire) {
                    return None;
                }
                let mut guard = client.lock().ok()?;
                if cancel.load(Ordering::Acquire) {
                    return None;
                }
                let mut synced_doc_version = None;
                if (prev_fp != shadow_fp || started_client.is_some())
                    && guard.sync_cells(shadow_cells).is_ok()
                {
                    synced_doc_version = Some(guard.document_version());
                }
                if cancel.load(Ordering::Acquire) {
                    return None;
                }
                (
                    guard.definition(&cell_id_bg, line, col).ok().flatten(),
                    synced_doc_version,
                )
            };
            Some((location, started_client, shadow_fp, synced_doc_version))
        });

        cx.spawn_in(window, async move |weak, cx| {
            let result = task.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                let prefs_changed = this.sync_lsp_preferences(cx);
                if this.lsp.config_generation != config_gen || this.lsp.backend == LspBackend::Off {
                    if let Some((_, Some(client), _, _)) = result {
                        shutdown_client_in_bg(client, cx);
                    }
                    if prefs_changed {
                        cx.notify();
                    }
                    return;
                }
                if allow_start {
                    this.lsp.starting = false;
                    this.lsp.start_attempted = true;
                }
                let Some((location, started_client, fp, synced_doc_version)) = result else {
                    return;
                };
                if let Some(client) = started_client {
                    this.install_lsp_client(client, cx);
                    this.lsp.document_fingerprint = fp;
                    if let Some(ver) = synced_doc_version {
                        this.lsp.synced_doc_version = Some(ver);
                        this.lsp.cached_diagnostics = None;
                    }
                    if std::mem::take(&mut this.lsp.sync_pending) {
                        this.schedule_lsp_sync(window, cx);
                    }
                } else if this.lsp.client.is_some() && synced_doc_version.is_some() {
                    this.lsp.document_fingerprint = fp;
                    this.lsp.synced_doc_version = synced_doc_version;
                    this.lsp.cached_diagnostics = None;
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
    existing_client: Option<Arc<Mutex<LspClient>>>,
    cells: Vec<(String, String)>,
    needs_sync: bool,
    expected_doc_version: Option<i32>,
    diag_timeout: Duration,
    cancel: Arc<AtomicBool>,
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
            Arc::new(Mutex::new(started))
        }
    };
    if cancel.load(Ordering::Acquire) {
        return None;
    }
    let (synced_ok, doc_version, diags) = {
        let mut guard = client.lock().ok()?;
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        let synced_ok = if needs_sync {
            guard.sync_cells(cells).is_ok()
        } else {
            true
        };
        let doc_version = guard.document_version();
        if !synced_ok {
            (false, doc_version, None)
        } else if !needs_sync && expected_doc_version.is_some_and(|v| v != doc_version) {
            return None;
        } else {
            let diags = wait_for_versioned_diagnostics(&guard, doc_version, diag_timeout, &cancel);
            (true, doc_version, diags)
        }
    };
    Some(LspSyncOutcome {
        client,
        synced_ok,
        doc_version,
        diagnostics: diags,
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

    fn spawn_fake_lsp_client(root: &std::path::Path) -> Arc<Mutex<LspClient>> {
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
        Arc::new(Mutex::new(LspClient::start(&launch, root).unwrap()))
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
        let (config_gen, fp) = window
            .update(cx, |book, _, cx| {
                book.sync_lsp_preferences(cx);
                book.lsp.starting = true;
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
                (book.lsp.config_generation, fp)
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
                assert!(!book.lsp.starting);
                assert!(book.lsp.diagnostics.is_empty());
                assert!(book.lsp.client.is_none());

                // Even if an in-flight startup callback now completes with the old config_gen,
                // live preference checking rejects and shuts down the newly started client.
                book.finish_lsp_sync_result(
                    config_gen,
                    fp,
                    Some(LspSyncOutcome {
                        client: Arc::clone(&client),
                        synced_ok: true,
                        doc_version: 1,
                        diagnostics: Some(HashMap::new()),
                    }),
                    w,
                    cx,
                );
                assert!(book.lsp.client.is_none());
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
                book.sync_lsp_preferences(cx);
                let config_gen = book.lsp.config_generation;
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
                    old_fp,
                    Some(LspSyncOutcome {
                        client: Arc::clone(&client),
                        synced_ok: true,
                        doc_version: 1,
                        diagnostics: Some(old_map),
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
                // Even when disconnected, test explicit invalidation & keystroke zero-copy behavior.
                book.lsp.invalidate_diagnostics();
                assert_eq!(book.lsp.shadow_collect_count.get(), before_collects);
                assert!(
                    book.lsp.diagnostics.is_empty(),
                    "pre-edit diagnostics must be suppressed once document changes"
                );
                let new_fp = fingerprint_cells(&book.collect_python_shadow_cells(cx));
                assert_ne!(new_fp, old_fp);

                // Simulate >400ms wait timeout (`diagnostics: None`): must NOT store stale
                // diagnostics or mark synced_fingerprint as caught up.
                book.finish_lsp_sync_result(
                    config_gen,
                    new_fp,
                    Some(LspSyncOutcome {
                        client: Arc::clone(&client),
                        synced_ok: true,
                        doc_version: 2,
                        diagnostics: None,
                    }),
                    w,
                    cx,
                );
                assert!(book.lsp.diagnostics.is_empty());
                assert_ne!(book.lsp.synced_fingerprint, new_fp);
                assert_eq!(book.lsp.document_fingerprint, new_fp);
                assert_eq!(book.lsp.synced_doc_version, Some(2));
                assert_eq!(book.lsp.pending_diag_polls, 1);

                // Once fresh matching diagnostics finally arrive (`diagnostics: Some(empty)`),
                // store them and mark synced.
                book.finish_lsp_sync_result(
                    config_gen,
                    new_fp,
                    Some(LspSyncOutcome {
                        client: Arc::clone(&client),
                        synced_ok: true,
                        doc_version: 2,
                        diagnostics: Some(HashMap::new()),
                    }),
                    w,
                    cx,
                );
                assert!(book.lsp.diagnostics.is_empty());
                assert_eq!(book.lsp.synced_fingerprint, new_fp);
                assert_eq!(book.lsp.diagnostics_fingerprint, new_fp);
                assert_eq!(book.lsp.pending_diag_polls, 0);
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
                let fp_a = fingerprint_cells(&book.collect_python_shadow_cells(cx));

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

                // 1. Silent server never publishes diagnostics: retry counter MUST be preserved
                // across debounced retry ticks for the same document and cap at MAX_DIAG_POLL_RETRIES (8).
                let first_prep = book
                    .prepare_debounced_lsp_sync(config_gen, cx)
                    .expect("initial sync must proceed");
                assert!(first_prep.3, "first tick for doc A needs didOpen/didChange");
                for expected_attempt in 1..=MAX_DIAG_POLL_RETRIES {
                    book.finish_lsp_sync_result(
                        config_gen,
                        fp_a,
                        Some(LspSyncOutcome {
                            client: Arc::clone(&client),
                            synced_ok: true,
                            doc_version: 1,
                            diagnostics: None,
                        }),
                        w,
                        cx,
                    );
                    assert_eq!(book.lsp.pending_diag_polls, expected_attempt);
                    if expected_attempt < MAX_DIAG_POLL_RETRIES {
                        // Debounced retry tick for same document must NOT reset pending_diag_polls!
                        let retry_prep = book
                            .prepare_debounced_lsp_sync(config_gen, cx)
                            .expect("retry tick before cap must proceed");
                        assert!(!retry_prep.3, "retry tick must not resend didChange");
                        assert_eq!(book.lsp.pending_diag_polls, expected_attempt);
                    }
                }
                // Once MAX_DIAG_POLL_RETRIES (8) is reached, prepare_debounced_lsp_sync MUST stop!
                assert!(
                    book.prepare_debounced_lsp_sync(config_gen, cx).is_none(),
                    "silent server must stop polling after 8 retries"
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
                    fp_a,
                    Some(LspSyncOutcome {
                        client: Arc::clone(&client),
                        synced_ok: true,
                        doc_version: 1,
                        diagnostics: Some(map_a),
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
        let client = Arc::new(Mutex::new(LspClient::start(&launch, dir.path()).unwrap()));

        // 1. Pre-cancelled background sync MUST NOT sync source or launch LSP!
        let pre_cancel = Arc::new(AtomicBool::new(true));
        let skipped = run_lsp_background_sync(
            LspBackend::Ty,
            None,
            dir.path().to_path_buf(),
            Some(Arc::clone(&client)),
            vec![("c1".into(), "bad".into())],
            true,
            None,
            Duration::from_millis(200),
            pre_cancel,
        );
        assert!(skipped.is_none());
        assert_eq!(
            client.lock().unwrap().document_version(),
            0,
            "cancelled request must never call sync_cells"
        );

        // 2. Sync v1 then v2: stale v1 notification arrives immediately, while v2 confirmed-empty
        // arrives after 160ms.
        let active_cancel = Arc::new(AtomicBool::new(false));
        {
            let mut guard = client.lock().unwrap();
            guard.sync_cells(vec![("c1".into(), "bad".into())]).unwrap();
            assert_eq!(guard.document_version(), 1);
            guard
                .sync_cells(vec![("c1".into(), "x = 1".into())])
                .unwrap();
            assert_eq!(guard.document_version(), 2);

            // Short timeout (60ms): stale v1 notification has arrived, yet version 2 is STILL pending -> None!
            let pending = wait_for_versioned_diagnostics(
                &guard,
                2,
                Duration::from_millis(60),
                &active_cancel,
            );
            assert!(
                pending.is_none(),
                "pre-edit v1 notification must NEVER satisfy post-edit v2 wait"
            );

            // Longer timeout (500ms): version 2 confirmed-empty diagnostics arrive -> Some(empty)!
            let confirmed = wait_for_versioned_diagnostics(
                &guard,
                2,
                Duration::from_millis(500),
                &active_cancel,
            );
            assert_eq!(
                confirmed,
                Some(HashMap::new()),
                "confirmed zero-error diagnostics for v2 must return Some(empty)"
            );
            let _ = guard.shutdown();
        }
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
