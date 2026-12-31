use crate::connection::explain;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use turbobook::feedback::Action as NotebookAction;
use turbobook::storage::{Notebook as ExportNotebook, StoredCell};

use anyhow::{Result, bail};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use gpui_kit::{
    App, AppContext as _, Context, Entity, EntityInputHandler as _, FocusHandle, Focusable as _,
    KeyDownEvent, ListAlignment, ListOffset, ListState, Pixels, PromptLevel, Subscription, Task,
    Window,
    base::input::{Enter, Escape, IndentInline, MoveDown, MoveUp, Rope, RopeExt as _},
    component::input::{EditorState, InputEvent, InputState},
    px,
};
use turbobook::{
    client::Client,
    editor::{Editor, Mode, merge_sources},
    protocol::{
        AcceptedCell, ActorKind, Cell, CellChange, CellKind, CellSubmission, Draft, Lifetime,
        MoveTarget, Output, OutputOwner, OutputRange, Projection, Reply, Request, Run, RunChange,
        RunScope, RunState, SessionChange, Snapshot, StreamFrame,
    },
};

use crate::{
    appearance::PaneTab,
    connection::{Connection, ReceivedFrame, request},
    output::{PresentedOutput, StreamChannel},
    preferences::EditingMode,
    transcript::Transcript,
};

fn state_kernel_generation(state: &turbobook::protocol::SessionState) -> u64 {
    state.kernel_generation
}

fn snapshot_kernel_generation(snapshot: &Snapshot) -> u64 {
    snapshot.kernel_generation
}

fn state_drive_sync_in_flight(state: &turbobook::protocol::SessionState) -> bool {
    state.drive_sync_in_flight
}

fn snapshot_drive_sync_in_flight(snapshot: &Snapshot) -> bool {
    snapshot.drive_sync_in_flight
}

pub(crate) fn state_drive_sync_operation_id(
    state: &turbobook::protocol::SessionState,
) -> Option<&str> {
    state.drive_sync_operation_id.as_deref()
}

pub(crate) fn snapshot_drive_sync_operation_id(snapshot: &Snapshot) -> Option<&str> {
    snapshot.drive_sync_operation_id.as_deref()
}

pub(crate) fn drive_pull_completion_fields(
    outcome: &turbobook::protocol::DrivePullCompletion,
) -> (&str, bool, bool) {
    (
        outcome.operation_id.as_str(),
        outcome.committed,
        outcome.discard_drafts,
    )
}

pub(crate) fn state_last_drive_pull_outcome(
    state: &turbobook::protocol::SessionState,
) -> Option<(&str, bool, bool)> {
    state
        .last_drive_pull_outcome
        .as_ref()
        .map(drive_pull_completion_fields)
}

pub(crate) fn snapshot_last_drive_pull_outcome(snapshot: &Snapshot) -> Option<(&str, bool, bool)> {
    snapshot
        .last_drive_pull_outcome
        .as_ref()
        .map(drive_pull_completion_fields)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DriveSyncReconcileSource {
    /// Subscription `SessionChange` or non-reconnected `Projection` (may be an earlier queued event).
    StreamEvent,
    /// Reconnected `Projection` tagged with the monotonic epoch at which its subscription started.
    ReconnectedProjection { subscription_epoch: u64 },
    /// Authoritative `Request::Status` / `Request::Snapshot` probe sent AFTER transport failure or
    /// reconnect, or a caught-up status reconciliation.
    AuthoritativeProbe,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DrivePullDiscardConfirmation {
    ConfirmedDiscard,
    ConfirmedPreserve,
    Unconfirmed,
}

pub(crate) fn notebook_path_digest(path: &Path) -> String {
    use sha2::{Digest as _, Sha256};
    format!("{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes()))
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct DriveSyncServerState {
    pub(crate) in_flight: bool,
    pub(crate) operation_id: Option<String>,
    /// `(operation_id, committed, discard_drafts)` from `DrivePullCompletion`.
    pub(crate) last_pull_outcome: Option<(String, bool, bool)>,
}

impl DriveSyncServerState {
    #[cfg(test)]
    pub(crate) fn from_in_flight(in_flight: bool) -> Self {
        Self {
            in_flight,
            operation_id: None,
            last_pull_outcome: None,
        }
    }

    pub(crate) fn from_session_state(state: &turbobook::protocol::SessionState) -> Self {
        Self {
            in_flight: state_drive_sync_in_flight(state),
            operation_id: state_drive_sync_operation_id(state).map(str::to_owned),
            last_pull_outcome: state_last_drive_pull_outcome(state)
                .map(|(op_id, committed, discard)| (op_id.to_owned(), committed, discard)),
        }
    }

    pub(crate) fn from_snapshot(snapshot: &Snapshot) -> Self {
        Self {
            in_flight: snapshot_drive_sync_in_flight(snapshot),
            operation_id: snapshot_drive_sync_operation_id(snapshot).map(str::to_owned),
            last_pull_outcome: snapshot_last_drive_pull_outcome(snapshot)
                .map(|(op_id, committed, discard)| (op_id.to_owned(), committed, discard)),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct NotebookStatusProbe {
    pub(crate) id: String,
    pub(crate) path: Option<PathBuf>,
    pub(crate) path_digest: Option<String>,
    pub(crate) event: u64,
    pub(crate) kernel_generation: u64,
    pub(crate) drive_state: DriveSyncServerState,
}

pub(crate) fn fetch_session_status(client: &Client) -> Result<NotebookStatusProbe> {
    let status = client.status()?;
    Ok(NotebookStatusProbe {
        id: status.id,
        path: status.path,
        path_digest: status.path_digest,
        event: status.event,
        kernel_generation: status.kernel_generation,
        drive_state: DriveSyncServerState {
            in_flight: status.drive_sync_in_flight,
            operation_id: status.drive_sync_operation_id,
            last_pull_outcome: status
                .last_drive_pull_outcome
                .as_ref()
                .map(drive_pull_completion_fields)
                .map(|(op_id, committed, discard)| (op_id.to_owned(), committed, discard)),
        },
    })
}

fn run_state_kernel_generation(run: &RunState) -> Option<u64> {
    run.kernel_generation
}

mod agents;
mod branches;
pub(crate) use branches::BranchCommand;
#[cfg(feature = "scroll-benchmark")]
mod benchmark;
mod keys;
pub(crate) use keys::{Destination, Inspector};
use turbobook::protocol::BlockAction;
mod remote_save;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ExportFormat {
    Ipynb,
    Py,
    Md,
    Html,
}

impl ExportFormat {
    pub(crate) fn extension(self) -> &'static str {
        match self {
            Self::Ipynb => "ipynb",
            Self::Py => "py",
            Self::Md => "md",
            Self::Html => "html",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct YankedCell {
    pub kind: CellKind,
    pub source: String,
}

#[derive(Default)]
struct SharedCellClipboard(Vec<YankedCell>);
impl gpui_kit::Global for SharedCellClipboard {}

pub(crate) const EMPTY_CELL: &str = "";
pub(crate) const EXPIRED_RUN_OUTPUT_MESSAGE: &str =
    "Output expired / unavailable — this run's output is no longer retained in session history.";

const PREVIEW_FIELDS: usize = 64;
const LIST_OVERDRAW: Pixels = px(260.);
const OUTPUT_OVERDRAW_ROW_MARGIN: usize = 3;
const MAX_OUTPUT_OVERDRAW_ROW_MARGIN: usize = 8;
const MAX_CACHED_OUTPUT_OWNERS: usize = 128;
const MAX_CACHED_OUTPUT_BYTES: usize = 128 * 1024 * 1024;

fn is_output_permanently_expired(error: &anyhow::Error) -> bool {
    use turbobook::protocol::{ErrorCause, SessionRefusal};
    if error.chain().any(|cause| {
        cause
            .downcast_ref::<SessionRefusal>()
            .is_some_and(|r| r.cause == Some(ErrorCause::NotFound) || r.code == "not_found")
    }) {
        return true;
    }
    let msg = format!("{error:#}").to_ascii_lowercase();
    msg.contains("no longer available")
        || msg.contains("output expired")
        || msg.contains("output does not exist")
}

pub(crate) struct Field {
    pub input: Entity<EditorState>,
    pub focus: FocusHandle,
    pub painted_cursor: std::cell::Cell<Option<usize>>,
    pub kind: CellKind,
    editor: Option<Box<Editor>>,
    pub lines: usize,
    needs_wrap_check: bool,
    wrap_check_pending: bool,
    base: Arc<str>,
    revision: Option<u64>,
    pub(crate) edit_generation: u64,
    programmatic_replace_pending: usize,
    programmatic_replace_text: Option<Arc<str>>,
    pub conflict: Option<Conflict>,
    _subscription: Subscription,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FieldSnapshot {
    pub(crate) editor_entity_id: gpui_kit::EntityId,
    pub(crate) text: String,
    pub(crate) edit_generation: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PendingDestructiveDrivePull {
    pub(crate) id: u64,
    pub(crate) operation_id: String,
    pub(crate) session_id: Option<String>,
    pub(crate) path: Option<PathBuf>,
    pub(crate) server_path: Option<PathBuf>,
    pub(crate) disconnected: bool,
    pub(crate) initiated_epoch: u64,
    pub(crate) recovery_epoch: Option<u64>,
    pub(crate) confirmed_started_at_event: Option<u64>,
    pub(crate) observed_competing_sync: bool,
    pub(crate) pending_status_probe_generation: Option<u64>,
    pub(crate) last_delayed_busy_probe_event: Option<u64>,
    pub(crate) drafts: HashMap<String, FieldSnapshot>,
}

struct DeferredDriveStatusReconcile {
    path: Option<PathBuf>,
    path_digest: Option<String>,
    drive_state: DriveSyncServerState,
    operation_id: Option<String>,
    recovery_epoch: u64,
    sync_operation_id: Option<String>,
    sync_recovery_epoch: Option<u64>,
    resume_generation: u64,
}

struct PendingResumedWidgetReplay {
    session_id: String,
    target_sequence: Option<u64>,
    awaiting_widgets: bool,
    reconcile_pull_on_catchup: Option<DeferredDriveStatusReconcile>,
    deferred_kernel_generation: Option<u64>,
}

impl Field {
    // Construct ModalKit only on interaction. A row visited by scrolling
    // needs the native view, but no key bindings or modal undo history.
    pub(crate) fn editor_mut(&mut self) -> &mut Editor {
        self.editor
            .get_or_insert_with(|| Box::new(Editor::new(&self.base, false)))
    }

    pub(crate) fn mode(&self) -> Mode {
        self.editor.as_deref().map_or(Mode::Normal, Editor::mode)
    }

    fn sync_editor(&mut self, source: &str, offset: usize) {
        if let Some(editor) = &mut self.editor
            && editor.source() != source
        {
            editor.sync(source, offset, editor.mode() == Mode::Insert);
        }
    }

    fn dirty(&self, id: &str, cx: &App) -> bool {
        (!id.is_empty() && self.revision.is_none())
            || self.input.read(cx).text() != self.base.as_ref()
    }

    fn replace_source_programmatic(
        &mut self,
        source: &str,
        window: &mut Window,
        cx: &mut App,
    ) -> usize {
        let (offset, changed) = replace_source_checked(&self.input, source, window, cx);
        if changed {
            self.programmatic_replace_pending += 1;
            self.programmatic_replace_text = Some(Arc::from(source));
        }
        offset
    }
}

pub(crate) struct Conflict {
    pub published: Option<String>,
    pub revision: Option<u64>,
}

#[derive(Default)]
pub(crate) struct CellRuns {
    pub latest: Option<String>,
    pub waiting: Vec<String>,
}

pub(crate) struct RunView {
    pub run: Run,
    pub kind: ActorKind,
    pub outputs: OutputRange,
}

#[derive(Clone)]
pub(crate) enum OutputItem {
    Result(Arc<PresentedOutput>),
    Stream(StreamChannel, Entity<Transcript>),
}

#[derive(Default)]
struct LoadedOutput {
    pending: Option<Arc<()>>,
    values: Vec<OutputItem>,
    has_copyable_result: bool,
    received: usize,
    requested: usize,
    error: Option<String>,
    estimated_bytes: usize,
    widget_ids: Vec<String>,
    kernel_generation: Option<u64>,
}

impl LoadedOutput {
    fn append(&mut self, outputs: Vec<PresentedOutput>, owner: &OutputOwner, cx: &mut App) {
        self.received += outputs.len();
        let mut outputs = outputs.into_iter().peekable();
        while let Some(output) = outputs.next() {
            self.estimated_bytes = self
                .estimated_bytes
                .saturating_add(output.estimated_bytes());
            if let Some(widget_id) = output.widget_id()
                && !self.widget_ids.iter().any(|id| id == widget_id)
            {
                self.widget_ids.push(widget_id.to_owned());
            }
            let PresentedOutput::Stream(channel, text) = output else {
                self.has_copyable_result = self.has_copyable_result || output.has_copyable_text();
                self.values.push(OutputItem::Result(Arc::new(output)));
                continue;
            };
            let view = match self.values.last() {
                Some(OutputItem::Stream(previous, view)) if *previous == channel => view.clone(),
                _ => {
                    let view = cx.new(|_| {
                        Transcript::with_channel(channel, matches!(owner, OutputOwner::Run { .. }))
                    });
                    self.values.push(OutputItem::Stream(channel, view.clone()));
                    view
                }
            };
            let mut batch = vec![text];
            while let Some(next_chunk) = outputs.next_if(
                |output| matches!(output, PresentedOutput::Stream(next, _) if *next == channel),
            ) {
                self.estimated_bytes = self
                    .estimated_bytes
                    .saturating_add(next_chunk.estimated_bytes());
                if let PresentedOutput::Stream(_, next_text) = next_chunk {
                    batch.push(next_text);
                }
            }
            view.update(cx, |transcript, cx| {
                transcript.extend(batch.into_iter(), cx);
            });
        }
    }
}

pub(crate) struct OutputView {
    pub values: Vec<OutputItem>,
    pub loading: bool,
    pub error: Option<String>,
}

#[derive(Clone, PartialEq)]
struct LocalDraft {
    cell: Option<String>,
    base_revision: Option<u64>,
    base: Arc<str>,
    source: Rope,
}

impl From<LocalDraft> for Draft {
    fn from(draft: LocalDraft) -> Self {
        Self {
            cell: draft.cell,
            base_revision: draft.base_revision,
            base: draft.base.to_string(),
            source: draft.source.to_string(),
        }
    }
}

type Action = Box<dyn FnOnce(&mut Notebook, &mut Window, &mut Context<Notebook>)>;
type CellAction = Box<dyn FnOnce(&mut Notebook, AcceptedCell, &mut Window, &mut Context<Notebook>)>;
type LeaveAction = Box<dyn FnOnce(&mut Notebook, &mut Window, &mut Context<Notebook>)>;

struct PublishedAction {
    accepted: AcceptedCell,
    finish: CellAction,
}

struct PendingCellReplacement {
    id: String,
    base_text: Arc<str>,
    base_revision: Option<u64>,
    source: String,
    run: bool,
}

pub(crate) struct SqlIntoEdit {
    pub cell_id: String,
    pub input: Entity<InputState>,
    pub initial_value: Option<String>,
    pub captured_revision: Option<u64>,
}

pub(crate) struct Notebook {
    #[cfg(target_os = "macos")]
    input_presentation: crate::presentation::InputPresentation,
    connection: Option<Connection>,
    pub(crate) remote: Option<crate::workspace_state::RemoteTab>,
    remote_save: Option<remote_save::RemoteSave>,
    generation: u64,
    subscription_generation: u64,
    pub(crate) resume_generation: u64,
    branches: branches::Branches,
    pub state: Option<Snapshot>,
    pub runs: HashMap<String, RunView>,
    run_kernel_generations: HashMap<String, Option<u64>>,
    pub scratch_count: usize,
    pub activity_rows: VecDeque<String>,
    pub activity_scroll: ListState,
    pub runs_by_cell: HashMap<String, CellRuns>,
    pub cell_outputs: HashMap<String, OutputRange>,
    pub fields: HashMap<String, Field>,
    preview_fields: VecDeque<String>,
    pub active: String,
    pub path: Option<PathBuf>,
    pub message: Option<String>,
    saved_notice: Option<(String, Task<()>)>,
    pub connecting: bool,
    pub discovered_pythons: Vec<turbobook::client::DiscoveredPython>,
    pub activity: bool,
    pub shell: crate::appearance::Shell,
    pub(crate) entity_id: gpui_kit::EntityId,
    pub workspace: Option<gpui_kit::WeakEntity<crate::workspace::Workspace>>,
    pub content_view: Option<Entity<crate::view::NotebookContent>>,
    pub palette: Option<crate::command_palette::CommandPalette>,
    pub find_bar: Option<crate::find_bar::FindBar>,
    pub variables_panel: crate::variables_panel::VariablesPanelState,
    pub schema_panel: crate::schema_panel::SchemaPanelState,
    pub lsp: crate::completion::LspManager,
    pub widgets: crate::widgets::WidgetHost,
    pub(crate) widget_client_id: String,
    pub(crate) kernel_generation: Option<u64>,
    pub plot_lightbox: Option<crate::output::Plot>,
    pub(crate) plot_lightbox_focus: FocusHandle,
    plot_lightbox_return_focus: Option<FocusHandle>,
    pub colab_runtimes: Vec<turbobook::colab::ColabRuntime>,
    pub colab_loading: bool,
    pub colab_forms: crate::colab_forms::ColabFormUiState,
    pub drive_modal: Option<crate::drive_ui::DriveModalState>,
    pub colab_download_modal: Option<crate::drive_ui::ColabDownloadModalState>,
    pub(crate) pending_drive_pull_confirm: Option<crate::drive_ui::PendingDrivePullConfirm>,
    next_drive_sync_id: u64,
    pub(crate) active_drive_sync_id: Option<u64>,
    pub(crate) active_drive_sync_operation_id: Option<String>,
    pub(crate) active_drive_sync_transport_lost: bool,
    pub(crate) active_drive_sync_recovery_epoch: Option<u64>,
    pub(crate) active_drive_sync_confirmed_event: Option<u64>,
    active_drive_sync_observed_competing: bool,
    active_drive_sync_pending_probe_generation: Option<u64>,
    active_drive_sync_delayed_busy_probe_event: Option<u64>,
    last_drive_sync_status_probe_epoch: Option<u64>,
    pub(crate) active_local_drive_push_id: Option<u64>,
    pub(crate) server_drive_sync_in_flight: bool,
    pub(crate) last_observed_drive_pull_outcome: Option<(String, bool, bool)>,
    last_drive_sync_state_event: u64,
    last_kernel_generation_event: u64,
    next_destructive_pull_id: u64,
    pub(crate) pending_destructive_pull: Option<PendingDestructiveDrivePull>,
    pub(crate) pending_local_drive_meta: Option<(PathBuf, turbobook::drive::DriveSyncMeta)>,
    pub(crate) local_draft_generation: u64,
    pub stdin_input: Option<(String, u64, Entity<InputState>)>,
    pub sql_into_edit: Option<SqlIntoEdit>,
    agents: agents::AgentPanel,
    pub scroll: ListState,
    pub rows: Vec<String>,
    positions: HashMap<String, usize>,
    pinned_editor: Option<String>,
    pub focus: FocusHandle,
    pub editing_mode: EditingMode,
    pub editing_markdown: Option<String>,
    pub collapsed_cells: HashSet<String>,
    pub collapsed_outputs: HashSet<String>,
    pub pending_delete: bool,
    pub pending_yank: bool,
    pub pending_fold: bool,
    pub(crate) controls: keys::Controls,
    font_size: Pixels,
    viewport_width: Pixels,
    estimate_heights: bool,
    outputs: HashMap<OutputOwner, LoadedOutput>,
    output_lru: VecDeque<OutputOwner>,
    cached_output_bytes: usize,
    widget_owners: HashMap<String, HashSet<OutputOwner>>,
    pending_reconnect_widget_owners: HashSet<OutputOwner>,
    pub(crate) unverified_widget_owners: HashSet<OutputOwner>,
    unverified_output_retry_attempts: HashMap<OutputOwner, u8>,
    pub(crate) pending_reconnect_widget_flush: bool,
    pending_resumed_widget_replay: Option<PendingResumedWidgetReplay>,
    pub(crate) status_probe_recovery_error: Option<String>,
    status_probe_subscription_recovery_attempted: bool,
    fresh_subscription_stale_retries: u8,
    detached_cell_runs: HashMap<String, HashSet<String>>,
    expired_run_outputs: HashSet<String>,
    pub(crate) stream_lines: HashMap<OutputOwner, usize>,
    stream_text: HashMap<OutputOwner, String>,
    pending_draft: Option<LocalDraft>,
    draft_saved: Option<LocalDraft>,
    unpublished_fields: HashSet<String>,
    draft_timer: Option<Task<()>>,
    sending_draft: bool,
    stream_task: Option<Task<()>>,
    publishing: bool,
    after_publish: Option<PublishedAction>,
    pending_replacements: VecDeque<PendingCellReplacement>,
    closing: bool,
    close_after_draft: bool,
    pending_close: bool,
    close_attempt_seq: u64,
    active_close_attempt: Option<u64>,
    close_editor_in_flight: bool,
    recovering: bool,
    _prefs_observer: Subscription,
    #[cfg(test)]
    force_output_eviction: bool,
    #[cfg(test)]
    drain_calls: usize,
    #[cfg(test)]
    pub(crate) test_connected_override: bool,
    #[cfg(test)]
    pub(crate) test_hold_submitted_cells: bool,
    #[cfg(test)]
    test_pending_submit_finish: Option<CellAction>,
    #[cfg(test)]
    pub(crate) test_submitted_cells: Vec<CellSubmission>,
    #[cfg(test)]
    pub(crate) test_sent_drafts: Vec<Option<Draft>>,
    #[cfg(test)]
    pub(crate) test_drive_sync_requests: Vec<Request>,
    #[cfg(test)]
    pub(crate) test_drive_sync_operation_ids: Vec<Option<String>>,
    #[cfg(test)]
    pub(crate) test_drive_sync_status_requests: usize,
    #[cfg(test)]
    pub(crate) test_status_probe_requests: Vec<(String, u64, u8)>,
    #[cfg(test)]
    pub(crate) test_subscription_recovery_attempts: usize,
    #[cfg(test)]
    pub(crate) test_retried_output_owners: Vec<OutputOwner>,
    #[cfg(test)]
    pub(crate) test_push_new_copy_paths: Vec<PathBuf>,
    #[cfg(test)]
    pub(crate) test_commands: Vec<Request>,
}

impl Notebook {
    pub(crate) fn new_in_workspace(
        path: Option<PathBuf>,
        project: Option<PathBuf>,
        workspace: gpui_kit::WeakEntity<crate::workspace::Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        set_document_title(path.as_deref(), window);
        let mut this = Self::unconnected(path, cx);
        this.workspace = Some(workspace);
        if let Some(root) = project {
            this.set_initial_project_root(root);
        }
        this.focus.focus(window, cx);
        this.connect(None, window, cx);
        this
    }

    pub(crate) fn tab_title(&self) -> String {
        let title = self.branch_title().map(str::to_owned).unwrap_or_else(|| {
            self.path
                .as_ref()
                .and_then(|path| path.file_name())
                .map_or_else(
                    || "Untitled".into(),
                    |name| name.to_string_lossy().into_owned(),
                )
        });
        if let Some(remote) = self.remote_connection() {
            format!("{title} · {}", remote.destination)
        } else {
            title
        }
    }

    pub(crate) fn is_dirty(&self) -> bool {
        self.state.as_ref().is_some_and(|state| state.dirty()) || self.has_draft()
    }

    pub(crate) fn is_running(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| state.active.is_some())
    }

    pub(crate) fn is_pristine_untitled(&self, cx: &App) -> bool {
        if self.path.is_some()
            || self.is_dirty()
            || self.is_running()
            || self.needs_close_confirmation(cx)
        {
            return false;
        }
        let Some(state) = self.state.as_ref() else {
            return self.fields.is_empty();
        };
        if state.cells.len() > 1 {
            return false;
        }
        if let Some(cell) = state.cells.first()
            && !cell.source.trim().is_empty()
        {
            return false;
        }
        self.fields
            .values()
            .all(|field| field.input.read(cx).value().trim().is_empty())
    }

    pub(crate) fn apply_chrome_state(&mut self, chrome: crate::appearance::ChromeState) {
        self.set_project_picker_open(chrome.navigator_open);
        self.shell.navigator_tab = chrome.navigator_tab;
        self.shell.pane_open = chrome.pane_open;
        self.shell.tab = chrome.pane_tab;
        self.shell.left_width = chrome.left_width;
        self.shell.right_width = chrome.right_width;
    }

    pub(crate) fn persist_workspace_chrome(&self, cx: &mut Context<Self>) {
        if let Some(workspace) = self
            .workspace
            .as_ref()
            .and_then(gpui_kit::WeakEntity::upgrade)
        {
            cx.defer(move |cx| {
                workspace.update(cx, |ws, cx| ws.sync_chrome_and_persist(cx));
            });
        }
    }

    pub(crate) fn unconnected(path: Option<PathBuf>, cx: &mut Context<Self>) -> Self {
        let scroll = ListState::new(0, ListAlignment::Top, LIST_OVERDRAW);
        let weak = cx.weak_entity();
        scroll.set_scroll_handler(move |_, window, cx| {
            let _ = weak.update(cx, |this, _| {
                this.controls.reading = Some(window.mouse_position().y);
            });
        });
        let _prefs_observer = cx.observe_global::<crate::preferences::Preferences>(|this, cx| {
            if this.sync_lsp_preferences(cx) {
                cx.notify();
            }
        });
        Self {
            connection: None,
            remote: None,
            remote_save: None,
            generation: 0,
            subscription_generation: 0,
            resume_generation: 0,
            branches: Default::default(),
            state: None,
            runs: HashMap::new(),
            run_kernel_generations: HashMap::new(),
            scratch_count: 0,
            activity_rows: VecDeque::new(),
            activity_scroll: ListState::new(0, ListAlignment::Top, px(150.)),
            runs_by_cell: HashMap::new(),
            cell_outputs: HashMap::new(),
            fields: HashMap::new(),
            preview_fields: VecDeque::new(),
            active: EMPTY_CELL.into(),
            path,
            message: None,
            saved_notice: None,
            connecting: false,
            discovered_pythons: Vec::new(),
            activity: false,
            shell: Default::default(),
            entity_id: cx.entity_id(),
            workspace: None,
            content_view: None,
            palette: None,
            find_bar: None,
            variables_panel: Default::default(),
            schema_panel: Default::default(),
            lsp: Default::default(),
            widgets: Default::default(),
            widget_client_id: uuid::Uuid::new_v4().to_string(),
            kernel_generation: None,
            plot_lightbox: None,
            plot_lightbox_focus: cx.focus_handle(),
            plot_lightbox_return_focus: None,
            colab_runtimes: Vec::new(),
            colab_loading: false,
            colab_forms: Default::default(),
            drive_modal: None,
            colab_download_modal: None,
            pending_drive_pull_confirm: None,
            next_drive_sync_id: 0,
            active_drive_sync_id: None,
            active_drive_sync_operation_id: None,
            active_drive_sync_transport_lost: false,
            active_drive_sync_recovery_epoch: None,
            active_drive_sync_confirmed_event: None,
            active_drive_sync_observed_competing: false,
            active_drive_sync_pending_probe_generation: None,
            active_drive_sync_delayed_busy_probe_event: None,
            last_drive_sync_status_probe_epoch: None,
            active_local_drive_push_id: None,
            server_drive_sync_in_flight: false,
            last_observed_drive_pull_outcome: None,
            last_drive_sync_state_event: 0,
            last_kernel_generation_event: 0,
            next_destructive_pull_id: 0,
            pending_destructive_pull: None,
            pending_local_drive_meta: None,
            local_draft_generation: 0,
            stdin_input: None,
            sql_into_edit: None,
            agents: Default::default(),
            scroll,
            rows: Vec::new(),
            positions: HashMap::new(),
            pinned_editor: None,
            focus: cx.focus_handle(),
            editing_mode: EditingMode::current(cx),
            editing_markdown: None,
            collapsed_cells: HashSet::new(),
            collapsed_outputs: HashSet::new(),
            pending_delete: false,
            pending_yank: false,
            pending_fold: false,
            controls: keys::Controls::default(),
            font_size: crate::preferences::FontSize::current(cx).px(),
            viewport_width: px(0.),
            estimate_heights: false,
            outputs: HashMap::new(),
            output_lru: VecDeque::new(),
            cached_output_bytes: 0,
            widget_owners: HashMap::new(),
            pending_reconnect_widget_owners: HashSet::new(),
            unverified_widget_owners: HashSet::new(),
            unverified_output_retry_attempts: HashMap::new(),
            pending_reconnect_widget_flush: false,
            pending_resumed_widget_replay: None,
            status_probe_recovery_error: None,
            status_probe_subscription_recovery_attempted: false,
            fresh_subscription_stale_retries: 0,
            detached_cell_runs: HashMap::new(),
            expired_run_outputs: HashSet::new(),
            stream_lines: HashMap::new(),
            stream_text: HashMap::new(),
            pending_draft: None,
            draft_saved: None,
            unpublished_fields: HashSet::new(),
            #[cfg(target_os = "macos")]
            input_presentation: Default::default(),
            draft_timer: None,
            sending_draft: false,
            stream_task: None,
            publishing: false,
            after_publish: None,
            pending_replacements: VecDeque::new(),
            closing: false,
            close_after_draft: false,
            pending_close: false,
            close_attempt_seq: 0,
            active_close_attempt: None,
            close_editor_in_flight: false,
            recovering: false,
            _prefs_observer,
            #[cfg(test)]
            force_output_eviction: false,
            #[cfg(test)]
            drain_calls: 0,
            #[cfg(test)]
            test_connected_override: false,
            #[cfg(test)]
            test_hold_submitted_cells: false,
            #[cfg(test)]
            test_pending_submit_finish: None,
            #[cfg(test)]
            test_submitted_cells: Vec::new(),
            #[cfg(test)]
            test_sent_drafts: Vec::new(),
            #[cfg(test)]
            test_drive_sync_requests: Vec::new(),
            #[cfg(test)]
            test_drive_sync_operation_ids: Vec::new(),
            #[cfg(test)]
            test_drive_sync_status_requests: 0,
            #[cfg(test)]
            test_status_probe_requests: Vec::new(),
            #[cfg(test)]
            test_subscription_recovery_attempts: 0,
            #[cfg(test)]
            test_retried_output_owners: Vec::new(),
            #[cfg(test)]
            test_push_new_copy_paths: Vec::new(),
            #[cfg(test)]
            test_commands: Vec::new(),
        }
    }

    pub(crate) fn remote_connection(&self) -> Option<&turbobook::hosting::SshConnection> {
        self.remote.as_ref().map(|remote| &remote.connection)
    }

    pub fn connect(
        &mut self,
        python: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.connecting {
            return;
        }
        let path = self.path.clone();
        self.connecting = true;
        self.message = None;
        self.saved_notice = None;
        let remote = self.remote.clone();
        let branch = self.branches.attached.clone();
        let generation = self.generation;
        if remote.is_none() && branch.is_none() {
            self.refresh_discovered_pythons(window, cx);
        }
        cx.notify();
        let connection = cx.background_spawn(async move {
            if let Some(branch) = branch {
                Connection::open_branch(&branch, remote.as_ref().map(|r| &r.connection))
            } else if let Some(remote) = remote {
                Connection::open_remote(
                    &remote.connection,
                    path.as_deref(),
                    python.as_deref(),
                    remote.session.as_deref(),
                )
            } else {
                Connection::open(path.as_deref(), python.as_deref())
            }
        });
        cx.spawn_in(window, async move |weak, cx| {
            let outcome = connection.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                if this.generation != generation {
                    return;
                }
                match outcome {
                    Ok((connection, frames)) => {
                        this.generation += 1;
                        this.resume_generation = this.resume_generation.wrapping_add(1);
                        this.status_probe_recovery_error = None;
                        this.status_probe_subscription_recovery_attempted = false;
                        this.fresh_subscription_stale_retries = 0;
                        if this.state.is_some() {
                            this.widgets.mark_reconnect_pending();
                        }
                        let reconnected_session_id = connection.session_id().to_owned();
                        if let Some(branch) = &mut this.branches.attached {
                            branch.session = Some(reconnected_session_id.clone());
                        }
                        if let Some(remote) = &mut this.remote {
                            remote.session = Some(reconnected_session_id.clone());
                        }
                        this.connection = Some(connection);
                        this.draft_saved = None;
                        this.subscribe(frames, window, cx);
                        this.agent_ssh_reconnected(cx);
                        this.on_manual_reconnect_connected(&reconnected_session_id, window, cx);
                    }
                    Err(error) => {
                        this.connecting = false;
                        this.connection_error(&error);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn connection_error(&mut self, error: &anyhow::Error) {
        self.message = Some(if self.branch_id().is_some() {
            eprintln!("Turbobook: {error:#}");
            "The branch is disconnected. Open it again from the parent notebook.".into()
        } else {
            explain(NotebookAction::Connect, error)
        });
    }

    pub(crate) fn on_manual_reconnect_connected(
        &mut self,
        session_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let retains_unresolved_pull = self.pending_destructive_pull.as_ref().is_some_and(|p| {
            p.disconnected
                && p.session_id
                    .as_deref()
                    .is_none_or(|expected| expected == session_id)
        });
        let retains_unresolved_sync = self.active_drive_sync_transport_lost
            && self
                .state
                .as_ref()
                .is_none_or(|state| state.id == session_id);
        if retains_unresolved_pull || retains_unresolved_sync {
            self.request_drive_sync_status_snapshot(Some(session_id), window, cx);
        }
    }

    pub(crate) fn disconnect_session(&mut self) {
        self.connection.take();
        self.branches.disconnected();
        self.generation += 1;
        self.subscription_generation = self.subscription_generation.wrapping_add(1);
        self.resume_generation = self.resume_generation.wrapping_add(1);
        self.widgets.requeue_in_flight_on_disconnect();
        self.pending_reconnect_widget_flush = false;
        self.pending_resumed_widget_replay = None;
        self.status_probe_recovery_error = None;
        self.status_probe_subscription_recovery_attempted = false;
        self.fresh_subscription_stale_retries = 0;
        self.reset_experiment_history();
        self.sending_draft = false;
        self.close_after_draft = false;
        self.pending_close = false;
        self.active_close_attempt = None;
        self.close_editor_in_flight = false;
        self.pending_drive_pull_confirm = None;
        self.active_drive_sync_id = None;
        self.active_drive_sync_operation_id = None;
        self.active_drive_sync_transport_lost = false;
        self.active_drive_sync_recovery_epoch = None;
        self.active_drive_sync_confirmed_event = None;
        self.active_drive_sync_observed_competing = false;
        self.active_drive_sync_pending_probe_generation = None;
        self.active_drive_sync_delayed_busy_probe_event = None;
        self.last_drive_sync_status_probe_epoch = None;
        self.server_drive_sync_in_flight = false;
        self.unverified_output_retry_attempts.clear();
        // Retain `active_local_drive_push_id` (independent local upload task),
        // `unverified_widget_owners` (still unverified across disconnect), and
        // `pending_destructive_pull` (reconciled on reconnect via authoritative server state).
        if let Some(pending) = &mut self.pending_destructive_pull {
            pending.disconnected = true;
            pending.recovery_epoch = Some(crate::connection::next_subscription_epoch());
            pending.pending_status_probe_generation = None;
            pending.last_delayed_busy_probe_event = None;
        }
        self.recovering = false;
        self.draft_timer.take();
        self.connecting = false;
        self.variables_panel.loading = false;
        self.colab_loading = false;
        self.pending_replacements.clear();
        self.reset_publish();
        #[cfg(test)]
        {
            self.test_pending_submit_finish = None;
        }
    }

    fn subscribe(
        &mut self,
        frames: async_channel::Receiver<Result<ReceivedFrame>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.subscription_generation = self.subscription_generation.wrapping_add(1);
        let sub_gen = self.subscription_generation;
        let executor = cx.background_executor().clone();
        self.stream_task = Some(cx.spawn_in(window, async move |weak, cx| {
            while let Ok(first) = frames.recv().await {
                let Ok(interval) = weak.update_in(cx, |this, window, cx| {
                    (this.subscription_generation == sub_gen).then(|| {
                        window
                            .refresh_interval(cx)
                            .unwrap_or(Duration::from_millis(16))
                    })
                }) else {
                    break;
                };
                let Some(interval) = interval else {
                    break;
                };
                executor.timer(interval).await;
                let Ok(keep) = weak.update_in(cx, |this, window, cx| {
                    if this.subscription_generation != sub_gen {
                        return false;
                    }
                    let mut changed = false;
                    for frame in std::iter::once(first)
                        .chain(std::iter::from_fn(|| frames.try_recv().ok()).take(63))
                    {
                        let Some(redraw) = this.stream_frame(frame, window, cx) else {
                            cx.notify();
                            return false;
                        };
                        changed |= redraw;
                        if this.subscription_generation != sub_gen {
                            if changed {
                                cx.notify();
                            }
                            return false;
                        }
                    }
                    if changed {
                        cx.notify();
                    }
                    true
                }) else {
                    break;
                };
                if !keep {
                    break;
                }
            }
        }));
    }

    pub(crate) fn stream_frame(
        &mut self,
        frame: Result<ReceivedFrame>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<bool> {
        match frame {
            Ok(ReceivedFrame {
                frame: StreamFrame::Projection(projection),
                reconnected,
                subscription_epoch,
            }) => {
                self.project_with_reconnect_at_epoch(
                    *projection,
                    reconnected,
                    subscription_epoch,
                    window,
                    cx,
                );
                Some(true)
            }
            Ok(ReceivedFrame {
                frame: StreamFrame::Change(change),
                ..
            }) => Some(self.apply(*change, window, cx)),
            Ok(ReceivedFrame {
                frame: StreamFrame::Resumed(cursor),
                ..
            }) => {
                self.agent_ssh_reconnected(cx);
                self.retry_failed_experiment_history(window, cx);
                self.begin_resumed_replay(cursor, window, cx);
                Some(false)
            }
            Err(error) => {
                let had_pending_close = self.pending_close || self.close_after_draft;
                self.disconnect_session();
                if had_pending_close {
                    self.cancel_pending_close(window, cx);
                }
                self.connection_error(&error);
                None
            }
        }
    }

    pub(crate) fn is_resumed_widget_replay_pending(&self) -> bool {
        self.pending_resumed_widget_replay.is_some()
    }

    pub(crate) fn widget_unverified_owners(&self, widget_id: &str) -> Vec<OutputOwner> {
        let Some(owners) = self.widget_owners.get(widget_id) else {
            return Vec::new();
        };
        owners
            .iter()
            .filter(|owner| self.unverified_widget_owners.contains(*owner))
            .cloned()
            .collect()
    }

    pub(crate) fn widget_verification_error(&self, widget_id: &str) -> Option<String> {
        let unverified = self.widget_unverified_owners(widget_id);
        if unverified.is_empty() {
            return None;
        }
        let detail = unverified
            .iter()
            .find_map(|owner| self.outputs.get(owner).and_then(|e| e.error.clone()))
            .unwrap_or_else(|| {
                "Could not verify widget output after reconnect. Retry to resume updates.".into()
            });
        Some(detail)
    }

    pub(crate) fn retry_unverified_widget_owners(
        &mut self,
        widget_id: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<OutputOwner> {
        let Some(owners) = self.widget_owners.get(widget_id) else {
            return Vec::new();
        };
        let unresolved: Vec<OutputOwner> = owners
            .iter()
            .filter(|owner| {
                self.unverified_widget_owners.contains(*owner)
                    || self.pending_reconnect_widget_owners.contains(*owner)
            })
            .cloned()
            .collect();
        let mut retried = Vec::new();
        let mut pruned_any = false;
        for owner in unresolved {
            if let Some(range) = self.output_range_for_owner(&owner) {
                self.retry_failed_output(range, window, cx);
                retried.push(owner);
            } else {
                self.unverified_widget_owners.remove(&owner);
                self.pending_reconnect_widget_owners.remove(&owner);
                self.unverified_output_retry_attempts.remove(&owner);
                self.prune_widget_owner_references(&owner);
                pruned_any = true;
            }
        }
        if pruned_any {
            self.try_flush_verified_reconnect_widgets(window, cx);
            cx.notify();
        }
        retried
    }

    pub(crate) fn is_widget_awaiting_reconnect_verification(&self, widget_id: &str) -> bool {
        if self.pending_reconnect_widget_owners.is_empty()
            && self.unverified_widget_owners.is_empty()
        {
            return false;
        }
        self.widget_owners.get(widget_id).is_some_and(|owners| {
            owners.iter().any(|owner| {
                self.pending_reconnect_widget_owners.contains(owner)
                    || self.unverified_widget_owners.contains(owner)
            })
        })
    }

    fn unverified_reconnect_widget_ids(&self) -> HashSet<String> {
        if self.pending_reconnect_widget_owners.is_empty()
            && self.unverified_widget_owners.is_empty()
        {
            return HashSet::new();
        }
        self.widget_owners
            .iter()
            .filter(|(_, owners)| {
                owners.iter().any(|owner| {
                    self.pending_reconnect_widget_owners.contains(owner)
                        || self.unverified_widget_owners.contains(owner)
                })
            })
            .map(|(widget_id, _)| widget_id.clone())
            .collect()
    }

    fn try_flush_verified_reconnect_widgets(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.pending_resumed_widget_replay.is_some() || !self.pending_reconnect_widget_flush {
            return;
        }
        let unverified = self.unverified_reconnect_widget_ids();
        self.flush_verified_widget_updates(&unverified, window, cx);
        if unverified.is_empty()
            && self.pending_reconnect_widget_owners.is_empty()
            && self.unverified_widget_owners.is_empty()
        {
            self.pending_reconnect_widget_flush = false;
        }
    }

    fn deferred_drive_status_matches_active(
        &self,
        deferred: &DeferredDriveStatusReconcile,
    ) -> bool {
        if deferred.resume_generation != self.resume_generation {
            return false;
        }
        if let Some(pending) = &self.pending_destructive_pull {
            if !pending.disconnected {
                return false;
            }
            let current_epoch = pending.recovery_epoch.unwrap_or(pending.initiated_epoch);
            if deferred.operation_id.as_deref() != Some(pending.operation_id.as_str())
                || deferred.recovery_epoch != current_epoch
            {
                return false;
            }
        } else if deferred.operation_id.is_some() && !self.active_drive_sync_transport_lost {
            return false;
        }
        if self.active_drive_sync_transport_lost {
            if deferred.sync_operation_id != self.active_drive_sync_operation_id
                || deferred.sync_recovery_epoch != self.active_drive_sync_recovery_epoch
                || self.active_drive_sync_recovery_epoch.is_none()
            {
                return false;
            }
        } else if self.active_drive_sync_id.is_some()
            || (deferred.sync_operation_id.is_some() && self.pending_destructive_pull.is_none())
        {
            return false;
        }
        true
    }

    fn prune_stale_deferred_drive_status(&mut self) {
        let stale = self
            .pending_resumed_widget_replay
            .as_ref()
            .and_then(|replay| replay.reconcile_pull_on_catchup.as_ref())
            .is_some_and(|deferred| !self.deferred_drive_status_matches_active(deferred));
        if stale {
            let drop_replay = if let Some(replay) = self.pending_resumed_widget_replay.as_mut() {
                replay.reconcile_pull_on_catchup = None;
                !replay.awaiting_widgets && replay.deferred_kernel_generation.is_none()
            } else {
                false
            };
            if drop_replay {
                self.pending_resumed_widget_replay = None;
            }
        }
    }

    fn record_pending_status_probe_generation(&mut self, probe_generation: u64) {
        if let Some(pending) = self.pending_destructive_pull.as_mut()
            && pending.disconnected
        {
            pending.pending_status_probe_generation = Some(probe_generation);
        }
        if self.active_drive_sync_transport_lost {
            self.active_drive_sync_pending_probe_generation = Some(probe_generation);
        }
    }

    fn clear_completed_status_probe_generation(&mut self, probe_generation: u64) {
        if let Some(pending) = self.pending_destructive_pull.as_mut()
            && pending.pending_status_probe_generation == Some(probe_generation)
        {
            pending.pending_status_probe_generation = None;
        }
        if self.active_drive_sync_pending_probe_generation == Some(probe_generation) {
            self.active_drive_sync_pending_probe_generation = None;
        }
    }

    fn maybe_finish_resumed_widget_replay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.prune_stale_deferred_drive_status();
        let caught_up = self
            .pending_resumed_widget_replay
            .as_ref()
            .is_some_and(|replay| {
                let Some(target) = replay.target_sequence else {
                    return false;
                };
                self.state
                    .as_ref()
                    .is_some_and(|state| state.id == replay.session_id && state.event >= target)
            });
        if caught_up {
            let finished = self
                .pending_resumed_widget_replay
                .take()
                .expect("caught up resumed replay");
            let target = finished.target_sequence.unwrap_or(0);
            if let Some(next_gen) = finished.deferred_kernel_generation
                && target >= self.last_kernel_generation_event
            {
                self.last_kernel_generation_event = target;
                self.sync_kernel_generation(next_gen);
            }
            if let Some(deferred) = finished.reconcile_pull_on_catchup
                && target >= self.last_drive_sync_state_event
                && self.deferred_drive_status_matches_active(&deferred)
            {
                self.clear_completed_status_probe_generation(deferred.resume_generation);
                self.reconcile_drive_sync_in_flight(
                    &finished.session_id,
                    deferred.path.as_deref(),
                    deferred.path_digest.as_deref(),
                    Some(target),
                    &deferred.drive_state,
                    DriveSyncReconcileSource::AuthoritativeProbe,
                    window,
                    cx,
                );
            }
            self.rehydrate_unverified_widget_owners(window, cx);
            self.try_flush_verified_reconnect_widgets(window, cx);
        }
    }

    fn on_stream_change_for_resumed_replay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .pending_resumed_widget_replay
            .as_ref()
            .is_some_and(|replay| replay.target_sequence.is_some())
        {
            self.maybe_finish_resumed_widget_replay(window, cx);
        }
    }

    fn clear_status_probe_recovery_state(&mut self) {
        if self.message.as_deref() == self.status_probe_recovery_error.as_deref() {
            self.message = None;
        }
        self.status_probe_recovery_error = None;
        self.status_probe_subscription_recovery_attempted = false;
        self.fresh_subscription_stale_retries = 0;
    }

    #[cfg(test)]
    pub(crate) fn finish_resumed_snapshot_reply(
        &mut self,
        expected_session: &str,
        snap: Snapshot,
        next_kernel_gen: u64,
        drive_state: DriveSyncServerState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let probe_generation = self.resume_generation;
        self.finish_resumed_status_reply(
            expected_session,
            probe_generation,
            NotebookStatusProbe {
                id: snap.id,
                path: snap.path,
                path_digest: None,
                event: snap.event,
                kernel_generation: next_kernel_gen,
                drive_state,
            },
            window,
            cx,
        );
    }

    pub(crate) fn finish_resumed_status_reply(
        &mut self,
        expected_session: &str,
        probe_generation: u64,
        status: NotebookStatusProbe,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Reject stale replies from earlier resume/probe attempts BEFORE mutating
        // replay state, kernel generation, or Drive pull state!
        if probe_generation != self.resume_generation {
            return;
        }
        let status_id = status.id;
        let status_path = status.path;
        let status_path_digest = status.path_digest;
        let status_event = status.event;
        let next_kernel_gen = status.kernel_generation;
        let drive_state = status.drive_state;
        // Ignore replies from an even earlier session after we already switched away.
        if self
            .state
            .as_ref()
            .is_some_and(|s| s.id != expected_session && s.id != status_id)
        {
            return;
        }
        self.clear_status_probe_recovery_state();
        self.prune_stale_deferred_drive_status();
        let session_changed = status_id != expected_session;
        if session_changed {
            if self
                .state
                .as_ref()
                .is_some_and(|s| s.id == status_id && status_event < s.event)
            {
                return;
            }
            self.clear_completed_status_probe_generation(probe_generation);
            self.pending_resumed_widget_replay = None;
            self.reset_kernel_widgets();
            self.reconcile_drive_sync_in_flight(
                &status_id,
                status_path.as_deref(),
                status_path_digest.as_deref(),
                Some(status_event),
                &drive_state,
                DriveSyncReconcileSource::AuthoritativeProbe,
                window,
                cx,
            );
            if self.connected() {
                self.recover_via_fresh_subscription(status_id, window, cx);
            }
            return;
        }
        // Check `status.event` against `current_event` BEFORE EVERY same-session branch
        // (including `kernel_changed` and Drive busy-flag / pull reconciliation)!
        let current_event = self.state.as_ref().map_or(0, |s| s.event);
        if status_event < current_event {
            self.clear_completed_status_probe_generation(probe_generation);
            if drive_state.in_flight {
                if let Some(pending) = self.pending_destructive_pull.as_mut()
                    && pending
                        .session_id
                        .as_deref()
                        .is_none_or(|expected| expected == status_id.as_str())
                {
                    if drive_state.operation_id.as_deref() == Some(pending.operation_id.as_str()) {
                        pending.confirmed_started_at_event = Some(
                            pending
                                .confirmed_started_at_event
                                .map_or(status_event, |prev| prev.max(status_event)),
                        );
                    } else {
                        pending.observed_competing_sync = true;
                    }
                }
                if self.active_drive_sync_id.is_some()
                    && self
                        .state
                        .as_ref()
                        .is_none_or(|state| state.id == status_id)
                {
                    if self
                        .active_drive_sync_operation_id
                        .as_deref()
                        .is_some_and(|op| drive_state.operation_id.as_deref() == Some(op))
                    {
                        self.active_drive_sync_confirmed_event = Some(
                            self.active_drive_sync_confirmed_event
                                .map_or(status_event, |prev| prev.max(status_event)),
                        );
                    } else {
                        self.active_drive_sync_observed_competing = true;
                    }
                }
            }
            // Older same-session status reply (same `resume_generation`, e.g., an event arrived
            // over the stream while the status probe was in flight): never overwrite newer
            // `drive_sync_in_flight: true` or `kernel_generation`, but if this post-failure probe
            // proves our unconfirmed disconnected pull is NOT running (and current state is also
            // idle and never confirmed it started), allow reconciling without deadlocking!
            let safe_idle_reconcile = !drive_state.in_flight
                && !self.server_drive_sync_in_flight
                && ((self.pending_destructive_pull.as_ref().is_some_and(|p| {
                    p.disconnected
                        && p.confirmed_started_at_event.is_none()
                        && drive_state.operation_id.as_deref() != Some(p.operation_id.as_str())
                })) || (self.active_drive_sync_transport_lost
                    && self.active_drive_sync_confirmed_event.is_none()
                    && drive_state.operation_id.as_deref()
                        != self.active_drive_sync_operation_id.as_deref()));
            if safe_idle_reconcile {
                self.reconcile_drive_sync_in_flight(
                    &status_id,
                    status_path.as_deref(),
                    status_path_digest.as_deref(),
                    None,
                    &drive_state,
                    DriveSyncReconcileSource::AuthoritativeProbe,
                    window,
                    cx,
                );
            }
            // If a delayed busy (or pre-start) status reply arrived for an older event AFTER a
            // newer idle event was already applied while a disconnected pull or transport-lost
            // sync is STILL unresolved, schedule ONE deduplicated current Request::Status probe
            // instead of silently ignoring it!
            let needs_delayed_followup = !self.server_drive_sync_in_flight
                && self.connected()
                && (self.pending_destructive_pull.as_ref().is_some_and(|p| {
                    p.disconnected
                        && p.session_id
                            .as_deref()
                            .is_none_or(|expected| expected == status_id.as_str())
                        && p.last_delayed_busy_probe_event != Some(current_event)
                }) || (self.active_drive_sync_transport_lost
                    && self
                        .state
                        .as_ref()
                        .is_none_or(|state| state.id == status_id)
                    && self.active_drive_sync_delayed_busy_probe_event != Some(current_event)));
            if needs_delayed_followup {
                if let Some(pending) = self.pending_destructive_pull.as_mut()
                    && pending.disconnected
                {
                    pending.last_delayed_busy_probe_event = Some(current_event);
                }
                if self.active_drive_sync_transport_lost {
                    self.active_drive_sync_delayed_busy_probe_event = Some(current_event);
                }
                self.request_drive_sync_status_snapshot(Some(&status_id), window, cx);
            }
            if let Some(replay) = self.pending_resumed_widget_replay.as_mut()
                && replay.session_id == status_id
            {
                let target = replay
                    .target_sequence
                    .map_or(status_event, |existing| existing.max(status_event));
                replay.target_sequence = Some(target);
            }
            self.maybe_finish_resumed_widget_replay(window, cx);
            return;
        }
        let kernel_changed = self
            .kernel_generation
            .is_some_and(|prev| prev != next_kernel_gen);
        if status_event == current_event {
            self.clear_completed_status_probe_generation(probe_generation);
            let higher_target_armed =
                self.pending_resumed_widget_replay
                    .as_ref()
                    .is_some_and(|r| {
                        r.session_id == status_id
                            && r.target_sequence
                                .is_some_and(|target| target > status_event)
                    });
            let higher_drive_target_armed = higher_target_armed
                && self
                    .pending_resumed_widget_replay
                    .as_ref()
                    .and_then(|r| r.reconcile_pull_on_catchup.as_ref())
                    .is_some_and(|d| self.deferred_drive_status_matches_active(d));
            if !higher_target_armed && kernel_changed {
                self.last_kernel_generation_event =
                    self.last_kernel_generation_event.max(status_event);
                self.sync_kernel_generation(next_kernel_gen);
            }
            if !higher_drive_target_armed {
                self.reconcile_drive_sync_in_flight(
                    &status_id,
                    status_path.as_deref(),
                    status_path_digest.as_deref(),
                    Some(status_event),
                    &drive_state,
                    DriveSyncReconcileSource::AuthoritativeProbe,
                    window,
                    cx,
                );
            }
            if let Some(replay) = self.pending_resumed_widget_replay.as_mut()
                && replay.session_id == status_id
            {
                let target = replay
                    .target_sequence
                    .map_or(status_event, |existing| existing.max(status_event));
                replay.target_sequence = Some(target);
                if target == status_event {
                    replay.reconcile_pull_on_catchup = None;
                    replay.deferred_kernel_generation = None;
                }
            }
            self.maybe_finish_resumed_widget_replay(window, cx);
            return;
        }
        // `status_event > current_event` (EVEN when `kernel_changed`!): NEVER jump
        // `self.state.event` ahead of queued `StreamFrame::Projection` / `Change` frames
        // in `(current_event + 1)..=status_event`.
        if drive_state.in_flight {
            self.clear_completed_status_probe_generation(probe_generation);
            self.server_drive_sync_in_flight = true;
            if let Some(pending) = self.pending_destructive_pull.as_mut()
                && pending
                    .session_id
                    .as_deref()
                    .is_none_or(|expected| expected == status_id.as_str())
            {
                // NEVER treat an unidentified (`operation_id: None`) in-flight op as confirmation
                // that our own pull is running — treat it as competing/ambiguous!
                if drive_state.operation_id.as_deref() == Some(pending.operation_id.as_str()) {
                    pending.confirmed_started_at_event = Some(
                        pending
                            .confirmed_started_at_event
                            .map_or(status_event, |prev| prev.max(status_event)),
                    );
                } else {
                    pending.observed_competing_sync = true;
                }
            }
            if self.active_drive_sync_id.is_some()
                && self
                    .state
                    .as_ref()
                    .is_none_or(|state| state.id == status_id)
            {
                if self
                    .active_drive_sync_operation_id
                    .as_deref()
                    .is_some_and(|op| drive_state.operation_id.as_deref() == Some(op))
                {
                    self.active_drive_sync_confirmed_event = Some(
                        self.active_drive_sync_confirmed_event
                            .map_or(status_event, |prev| prev.max(status_event)),
                    );
                } else {
                    self.active_drive_sync_observed_competing = true;
                }
            }
        }
        let needs_pull_reconcile = self
            .pending_destructive_pull
            .as_ref()
            .is_some_and(|pending| pending.disconnected)
            || self.active_drive_sync_transport_lost
            || self.server_drive_sync_in_flight != drive_state.in_flight;
        if !needs_pull_reconcile {
            self.clear_completed_status_probe_generation(probe_generation);
        }
        let originating_pull = self
            .pending_destructive_pull
            .as_ref()
            .filter(|p| p.disconnected);
        let originating_sync_op = self
            .active_drive_sync_transport_lost
            .then(|| self.active_drive_sync_operation_id.clone())
            .flatten();
        let originating_sync_epoch = self
            .active_drive_sync_transport_lost
            .then_some(self.active_drive_sync_recovery_epoch)
            .flatten();
        let deferred_pull = needs_pull_reconcile.then_some(DeferredDriveStatusReconcile {
            path: status_path,
            path_digest: status_path_digest,
            drive_state,
            operation_id: originating_pull
                .map(|p| p.operation_id.clone())
                .or_else(|| originating_sync_op.clone()),
            recovery_epoch: originating_pull
                .map(|p| p.recovery_epoch.unwrap_or(p.initiated_epoch))
                .or(originating_sync_epoch)
                .unwrap_or(0),
            sync_operation_id: originating_sync_op,
            sync_recovery_epoch: originating_sync_epoch,
            resume_generation: probe_generation,
        });
        let deferred_kgen = kernel_changed.then_some(next_kernel_gen);
        if let Some(replay) = self.pending_resumed_widget_replay.as_mut()
            && replay.session_id == status_id
        {
            let target = replay
                .target_sequence
                .map_or(status_event, |existing| existing.max(status_event));
            let upgrading = replay
                .target_sequence
                .is_none_or(|existing| status_event >= existing);
            replay.target_sequence = Some(target);
            if upgrading {
                if deferred_pull.is_some() {
                    replay.reconcile_pull_on_catchup = deferred_pull;
                }
                if deferred_kgen.is_some() {
                    replay.deferred_kernel_generation = deferred_kgen;
                }
            }
        } else if deferred_pull.is_some() || deferred_kgen.is_some() {
            self.pending_resumed_widget_replay = Some(PendingResumedWidgetReplay {
                session_id: status_id,
                target_sequence: Some(status_event),
                awaiting_widgets: false,
                reconcile_pull_on_catchup: deferred_pull,
                deferred_kernel_generation: deferred_kgen,
            });
        }
        self.maybe_finish_resumed_widget_replay(window, cx);
    }

    fn begin_resumed_replay(
        &mut self,
        cursor: turbobook::protocol::Cursor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Bump `resume_generation` on EVERY `StreamFrame::Resumed` so any delayed status probe
        // from an earlier resume attempt is rejected before mutating replay or Drive state!
        self.resume_generation = self.resume_generation.wrapping_add(1);
        let probe_generation = self.resume_generation;
        self.status_probe_subscription_recovery_attempted = false;
        self.fresh_subscription_stale_retries = 0;
        let has_live_widgets = self.widgets.has_live_widgets() || !self.widget_owners.is_empty();
        let has_widget_work = has_live_widgets
            || self.widgets.has_reconnect_work()
            || !self.pending_reconnect_widget_owners.is_empty()
            || !self.unverified_widget_owners.is_empty();
        let has_disconnected_pull = self
            .pending_destructive_pull
            .as_ref()
            .is_some_and(|pending| pending.disconnected)
            || self.active_drive_sync_transport_lost;
        if has_widget_work {
            self.pending_reconnect_widget_flush = true;
            self.pending_resumed_widget_replay = Some(PendingResumedWidgetReplay {
                session_id: cursor.session.clone(),
                target_sequence: None,
                awaiting_widgets: true,
                reconcile_pull_on_catchup: None,
                deferred_kernel_generation: None,
            });
        }
        if self.connected() && (has_widget_work || has_disconnected_pull) {
            if has_disconnected_pull {
                self.last_drive_sync_status_probe_epoch =
                    Some(crate::connection::next_subscription_epoch());
                self.record_pending_status_probe_generation(probe_generation);
            }
            self.request_resumed_status_probe(cursor.session, probe_generation, 0, window, cx);
        }
    }

    fn request_resumed_status_probe(
        &mut self,
        expected_session: String,
        probe_generation: u64,
        attempt: u8,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        #[cfg(test)]
        {
            self.test_status_probe_requests.push((
                expected_session.clone(),
                probe_generation,
                attempt,
            ));
            if self.connection.is_none() && self.test_connected_override {
                return;
            }
        }
        let Some(connection) = &self.connection else {
            return;
        };
        let client = connection.client();
        let generation = self.generation;
        let task = cx.background_spawn(async move { fetch_session_status(&client) });
        cx.spawn_in(window, async move |weak, cx| {
            let result = task.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                if this.generation != generation || this.resume_generation != probe_generation {
                    return;
                }
                match result {
                    Ok(status) => {
                        this.finish_resumed_status_reply(
                            &expected_session,
                            probe_generation,
                            status,
                            window,
                            cx,
                        );
                    }
                    Err(error) => {
                        this.handle_resumed_status_probe_failure(
                            expected_session,
                            probe_generation,
                            attempt,
                            &error,
                            window,
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    }

    pub(crate) fn handle_resumed_status_probe_failure(
        &mut self,
        expected_session: String,
        probe_generation: u64,
        attempt: u8,
        error: &anyhow::Error,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if probe_generation != self.resume_generation {
            return;
        }
        // NEVER falsely declare resumed replay complete on a failed status probe;
        // retry with bounded backoff, then fall back to a fresh subscription (which
        // streams a complete `Projection` supporting >64 MiB notebooks) and surface a
        // visible Retry recovery action if recovery still fails!
        const MAX_STATUS_PROBE_RETRIES: u8 = 3;
        let still_waiting_replay =
            self.pending_resumed_widget_replay
                .as_ref()
                .is_some_and(|replay| {
                    replay.session_id == expected_session && replay.target_sequence.is_none()
                });
        let still_waiting_drive = self
            .pending_destructive_pull
            .as_ref()
            .is_some_and(|pending| pending.disconnected)
            || self.active_drive_sync_transport_lost;
        if !still_waiting_replay && !still_waiting_drive {
            return;
        }
        if attempt < MAX_STATUS_PROBE_RETRIES && self.connected() {
            let delay = Duration::from_millis(250 * u64::from(1u8 << attempt.min(3)));
            let generation = self.generation;
            let timer = cx.background_executor().timer(delay);
            cx.spawn_in(window, async move |weak, cx| {
                timer.await;
                let _ = weak.update_in(cx, |this, window, cx| {
                    if this.generation == generation
                        && this.resume_generation == probe_generation
                        && this.connected()
                    {
                        this.request_resumed_status_probe(
                            expected_session,
                            probe_generation,
                            attempt + 1,
                            window,
                            cx,
                        );
                    }
                });
            })
            .detach();
            return;
        }
        if !self.status_probe_subscription_recovery_attempted {
            self.status_probe_subscription_recovery_attempted = true;
            self.fresh_subscription_stale_retries = 0;
            self.recover_via_fresh_subscription(expected_session, window, cx);
        } else {
            self.clear_completed_status_probe_generation(probe_generation);
            let detail = format!(
                "Unable to verify session status after reconnect ({error:#}). Retry to refresh the notebook."
            );
            self.status_probe_recovery_error = Some(detail.clone());
            self.message = Some(detail);
            cx.notify();
        }
    }

    fn recover_via_fresh_subscription(
        &mut self,
        expected_session: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let generation = self.generation;
        let probe_generation = self.resume_generation;
        #[cfg(test)]
        {
            self.test_subscription_recovery_attempts += 1;
            if self.connection.is_none() && self.test_connected_override {
                return;
            }
        }
        let Some(starter) = self
            .connection
            .as_ref()
            .map(Connection::fresh_subscription_starter)
        else {
            self.finish_fresh_subscription_recovery(
                &expected_session,
                generation,
                probe_generation,
                Err(anyhow::anyhow!("session is disconnected")),
                window,
                cx,
            );
            return;
        };
        let task = cx.background_spawn(async move { starter.open() });
        cx.spawn_in(window, async move |weak, cx| {
            let outcome = task.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                if this.generation == generation && this.resume_generation == probe_generation {
                    this.finish_fresh_subscription_recovery(
                        &expected_session,
                        generation,
                        probe_generation,
                        outcome,
                        window,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    pub(crate) fn finish_fresh_subscription_recovery(
        &mut self,
        expected_session: &str,
        expected_generation: u64,
        expected_probe_generation: u64,
        outcome: Result<crate::connection::FreshSubscription>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Verify BOTH `generation` AND `resume_generation` before applying EITHER `Ok` or `Err`!
        if self.generation != expected_generation
            || self.resume_generation != expected_probe_generation
        {
            return;
        }
        if self
            .state
            .as_ref()
            .is_some_and(|s| s.id != expected_session)
            && self.connection_session_id() != Some(expected_session)
        {
            return;
        }
        match outcome {
            Ok(fresh) => {
                // Validate the fresh subscription's initial `Projection` session & event number
                // BEFORE retiring the existing reader or clearing recovery state! If the existing
                // reader already advanced past this fresh Projection, drop the stale fresh
                // subscription cleanly without retiring the existing reader and retry (bounded).
                let Some(initial_cursor) = fresh.initial_projection_cursor().cloned() else {
                    drop(fresh);
                    self.clear_completed_status_probe_generation(expected_probe_generation);
                    let detail = "Unable to verify session status after reconnect (fresh subscription did not start with a complete Projection). Retry to refresh the notebook.".to_owned();
                    self.status_probe_recovery_error = Some(detail.clone());
                    self.message = Some(detail);
                    cx.notify();
                    return;
                };
                if initial_cursor.session != expected_session {
                    drop(fresh);
                    self.clear_completed_status_probe_generation(expected_probe_generation);
                    let detail = "Unable to verify session status after reconnect (fresh subscription returned a different session). Retry to refresh the notebook.".to_owned();
                    self.status_probe_recovery_error = Some(detail.clone());
                    self.message = Some(detail);
                    cx.notify();
                    return;
                }
                let obsolete_projection = self.state.as_ref().is_some_and(|s| {
                    s.id == initial_cursor.session && initial_cursor.sequence < s.event
                });
                if obsolete_projection {
                    drop(fresh);
                    const MAX_FRESH_SUBSCRIPTION_STALE_RETRIES: u8 = 3;
                    if self.fresh_subscription_stale_retries < MAX_FRESH_SUBSCRIPTION_STALE_RETRIES
                        && self.connected()
                    {
                        self.fresh_subscription_stale_retries += 1;
                        self.recover_via_fresh_subscription(
                            expected_session.to_owned(),
                            window,
                            cx,
                        );
                    } else {
                        self.clear_completed_status_probe_generation(expected_probe_generation);
                        let detail = "Unable to verify session status after reconnect (fresh subscription returned an obsolete snapshot). Retry to refresh the notebook.".to_owned();
                        self.status_probe_recovery_error = Some(detail.clone());
                        self.message = Some(detail);
                    }
                    cx.notify();
                    return;
                }

                // Replace ONLY the subscription reader handle on `self.connection`:
                // keep `self.connection`, `self.actor`, `self.attachment`, `self.draft_saved`,
                // AND `self.generation` UNCHANGED so draft ownership and in-flight RPC replies
                // continue cleanly!
                let (first_frame, frames) = if let Some(connection) = self.connection.as_mut() {
                    connection.install_fresh_subscription(fresh)
                } else {
                    #[cfg(test)]
                    {
                        if self.test_connected_override {
                            let mut fresh = fresh;
                            let first_frame = fresh.take_first_frame_for_test();
                            let frames = fresh.take_frames_for_test();
                            (first_frame, frames)
                        } else {
                            return;
                        }
                    }
                    #[cfg(not(test))]
                    {
                        return;
                    }
                };
                self.clear_status_probe_recovery_state();
                self.widgets.mark_reconnect_pending();
                if let Some(session_id) = self.connection_session_id().map(str::to_owned) {
                    if let Some(branch) = &mut self.branches.attached {
                        branch.session = Some(session_id.clone());
                    }
                    if let Some(remote) = &mut self.remote {
                        remote.session = Some(session_id);
                    }
                }
                // Bump `subscription_generation` via `subscribe` so any late queued frames from
                // the retired old reader are ignored while `self.generation` stays unchanged!
                self.subscribe(frames, window, cx);
                let _ = self.stream_frame(Ok(first_frame), window, cx);
                self.agent_ssh_reconnected(cx);
            }
            Err(error) => {
                self.clear_completed_status_probe_generation(expected_probe_generation);
                let detail = format!(
                    "Unable to verify session status after reconnect ({error:#}). Retry to refresh the notebook."
                );
                self.status_probe_recovery_error = Some(detail.clone());
                self.message = Some(detail);
            }
        }
        cx.notify();
    }

    pub(crate) fn retry_resumed_status_recovery(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_status_probe_recovery_state();
        self.resume_generation = self.resume_generation.wrapping_add(1);
        let probe_generation = self.resume_generation;
        let session_id = self
            .pending_resumed_widget_replay
            .as_ref()
            .map(|r| r.session_id.clone())
            .or_else(|| self.connection_session_id().map(str::to_owned))
            .or_else(|| self.state.as_ref().map(|s| s.id.clone()));
        if self.connected() {
            if let Some(session_id) = session_id {
                self.record_pending_status_probe_generation(probe_generation);
                self.request_resumed_status_probe(session_id, probe_generation, 0, window, cx);
            }
        } else {
            self.connect(None, window, cx);
        }
        cx.notify();
    }

    pub(crate) fn request_drive_sync_status_snapshot(
        &mut self,
        expected_session: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        #[cfg(test)]
        {
            self.test_drive_sync_status_requests += 1;
        }
        self.resume_generation = self.resume_generation.wrapping_add(1);
        let probe_generation = self.resume_generation;
        self.last_drive_sync_status_probe_epoch =
            Some(crate::connection::next_subscription_epoch());
        self.status_probe_subscription_recovery_attempted = false;
        self.fresh_subscription_stale_retries = 0;
        let session = expected_session
            .map(str::to_owned)
            .or_else(|| self.connection_session_id().map(str::to_owned))
            .or_else(|| self.state.as_ref().map(|s| s.id.clone()));
        if let Some(session_id) = session
            && self.connected()
        {
            self.record_pending_status_probe_generation(probe_generation);
            self.request_resumed_status_probe(session_id, probe_generation, 0, window, cx);
        }
    }

    fn downgrade_all_cached_widgets(&mut self) {
        for entry in self.outputs.values_mut() {
            entry.widget_ids.clear();
            for item in &mut entry.values {
                if let OutputItem::Result(presented) = item
                    && let PresentedOutput::Widget(spec) = presented.as_ref()
                {
                    let replacement = match spec.as_ref() {
                        crate::widgets::WidgetSpec::Markdown { text } => {
                            PresentedOutput::Markdown(text.clone().into())
                        }
                        other => PresentedOutput::Text(other.plain_summary().into()),
                    };
                    *presented = Arc::new(replacement);
                }
            }
        }
    }

    fn downgrade_cached_widgets_for_owner(&mut self, owner: &OutputOwner) {
        let Some(entry) = self.outputs.get_mut(owner) else {
            return;
        };
        entry.widget_ids.clear();
        for item in &mut entry.values {
            if let OutputItem::Result(presented) = item
                && let PresentedOutput::Widget(spec) = presented.as_ref()
            {
                let replacement = match spec.as_ref() {
                    crate::widgets::WidgetSpec::Markdown { text } => {
                        PresentedOutput::Markdown(text.clone().into())
                    }
                    other => PresentedOutput::Text(other.plain_summary().into()),
                };
                *presented = Arc::new(replacement);
            }
        }
    }

    fn prune_widget_owner_references(&mut self, owner: &OutputOwner) {
        let mut pruned_widgets = Vec::new();
        self.widget_owners.retain(|widget_id, owners| {
            owners.remove(owner);
            if owners.is_empty() {
                pruned_widgets.push(widget_id.clone());
                false
            } else {
                true
            }
        });
        for widget_id in pruned_widgets {
            self.widgets.prune_id(&widget_id);
        }
    }

    fn reset_kernel_widgets(&mut self) {
        self.widgets.clear();
        self.widget_owners.clear();
        self.pending_reconnect_widget_owners.clear();
        self.unverified_widget_owners.clear();
        self.unverified_output_retry_attempts.clear();
        self.pending_reconnect_widget_flush = false;
        if let Some(replay) = self.pending_resumed_widget_replay.as_mut() {
            if replay.reconcile_pull_on_catchup.is_some() {
                replay.deferred_kernel_generation = None;
            } else {
                self.pending_resumed_widget_replay = None;
            }
        }
        self.reset_widget_client_identity();
        self.downgrade_all_cached_widgets();
    }

    fn sync_kernel_generation(&mut self, next_generation: u64) -> bool {
        let changed = self
            .kernel_generation
            .is_some_and(|prev| prev != next_generation);
        self.kernel_generation = Some(next_generation);
        if changed {
            self.reset_kernel_widgets();
        }
        changed
    }

    pub(crate) fn drive_pull_direct_reply_confirmation(
        &self,
        operation_id: Option<&str>,
        outcome_conflict: bool,
    ) -> DrivePullDiscardConfirmation {
        if outcome_conflict {
            return DrivePullDiscardConfirmation::ConfirmedPreserve;
        }
        let Some(op_id) = operation_id else {
            return DrivePullDiscardConfirmation::Unconfirmed;
        };
        let Some((observed_op, committed, discard_drafts)) =
            self.last_observed_drive_pull_outcome.as_ref()
        else {
            return DrivePullDiscardConfirmation::Unconfirmed;
        };
        if observed_op != op_id {
            return DrivePullDiscardConfirmation::Unconfirmed;
        }
        if *committed && *discard_drafts {
            DrivePullDiscardConfirmation::ConfirmedDiscard
        } else {
            DrivePullDiscardConfirmation::ConfirmedPreserve
        }
    }

    fn has_pending_drive_recovery_newer_than(&self, subscription_epoch: u64) -> bool {
        let pending_pull_waiting = self
            .pending_destructive_pull
            .as_ref()
            .is_some_and(|p| p.disconnected);
        let sync_loss_waiting = self.active_drive_sync_transport_lost;
        if !pending_pull_waiting && !sync_loss_waiting {
            return false;
        }
        let older_than_pull = self.pending_destructive_pull.as_ref().is_some_and(|p| {
            p.disconnected && subscription_epoch <= p.recovery_epoch.unwrap_or(p.initiated_epoch)
        });
        let older_than_sync = sync_loss_waiting
            && self
                .active_drive_sync_recovery_epoch
                .is_some_and(|e| subscription_epoch <= e);
        let older_than_probe = self
            .last_drive_sync_status_probe_epoch
            .is_some_and(|e| subscription_epoch <= e);
        older_than_pull || older_than_sync || older_than_probe
    }

    fn pending_pull_matches_path_digest(
        &self,
        pending: &PendingDestructiveDrivePull,
        digest: &str,
    ) -> bool {
        for candidate in [pending.server_path.as_deref(), pending.path.as_deref()]
            .into_iter()
            .flatten()
        {
            if notebook_path_digest(candidate) == digest {
                return true;
            }
            if self.remote.is_none() {
                if let Ok(canon) = std::fs::canonicalize(candidate)
                    && notebook_path_digest(&canon) == digest
                {
                    return true;
                }
                if let Ok(abs) = turbobook::absolute(candidate)
                    && notebook_path_digest(&abs) == digest
                {
                    return true;
                }
            }
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn reconcile_drive_sync_in_flight(
        &mut self,
        session_id: &str,
        path: Option<&Path>,
        path_digest: Option<&str>,
        source_event: Option<u64>,
        drive_state: &DriveSyncServerState,
        source: DriveSyncReconcileSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(ev) = source_event {
            if ev < self.last_drive_sync_state_event {
                return;
            }
            self.last_drive_sync_state_event = ev;
        }
        if let Some(outcome) = &drive_state.last_pull_outcome {
            self.last_observed_drive_pull_outcome = Some(outcome.clone());
        }
        let confirmed_active_floor = self
            .active_drive_sync_confirmed_event
            .into_iter()
            .chain(
                self.pending_destructive_pull
                    .as_ref()
                    .and_then(|pending| pending.confirmed_started_at_event),
            )
            .max();
        let is_earlier_than_confirmed_active =
            !matches!(source, DriveSyncReconcileSource::AuthoritativeProbe)
                && source_event
                    .zip(confirmed_active_floor)
                    .is_some_and(|(ev, floor)| ev < floor);
        if !is_earlier_than_confirmed_active || drive_state.in_flight {
            self.server_drive_sync_in_flight = drive_state.in_flight;
        }
        let mut schedule_sync_competing_followup = false;
        if self.active_drive_sync_id.is_some() {
            let same_session = self
                .state
                .as_ref()
                .is_none_or(|state| state.id == session_id);
            let active_op = self.active_drive_sync_operation_id.as_deref();
            // NEVER treat an unidentified (`operation_id: None`) in-flight op as confirmation
            // that our own Drive sync is running — treat it as competing/ambiguous!
            let sync_still_active = drive_state.in_flight
                && active_op.is_some()
                && drive_state.operation_id.as_deref() == active_op;
            let competing_active = same_session && drive_state.in_flight && !sync_still_active;
            if sync_still_active && same_session {
                if let Some(ev) = source_event {
                    self.active_drive_sync_confirmed_event = Some(
                        self.active_drive_sync_confirmed_event
                            .map_or(ev, |prev| prev.max(ev)),
                    );
                }
            } else if competing_active {
                // Record competing or unidentified in-flight ops BOTH before AND after transport
                // failure is detected.
                self.active_drive_sync_observed_competing = true;
            } else if self.active_drive_sync_transport_lost {
                let matching_pull_completion = active_op.is_some_and(|op| {
                    drive_state
                        .last_pull_outcome
                        .as_ref()
                        .is_some_and(|(done_op, _, _)| done_op == op)
                });
                let confirmed_after_start = self
                    .active_drive_sync_confirmed_event
                    .zip(source_event)
                    .is_some_and(|(start, ev)| ev > start)
                    && !drive_state.in_flight
                    && drive_state.operation_id.as_deref() != active_op;
                let coupled_destructive_pull = self
                    .pending_destructive_pull
                    .as_ref()
                    .is_some_and(|p| active_op == Some(p.operation_id.as_str()));
                let sync_floor_ok = source_event
                    .zip(self.active_drive_sync_confirmed_event)
                    .is_none_or(|(ev, floor)| ev >= floor);
                let reconnect_after_sync = matches!(
                    source,
                    DriveSyncReconcileSource::ReconnectedProjection { subscription_epoch }
                        if self
                            .active_drive_sync_recovery_epoch
                            .is_none_or(|epoch| subscription_epoch > epoch)
                );
                let probe_confirms_absent = (source
                    == DriveSyncReconcileSource::AuthoritativeProbe
                    || reconnect_after_sync)
                    && !drive_state.in_flight
                    && drive_state.operation_id.as_deref() != active_op
                    && sync_floor_ok;
                let may_release = !same_session
                    || matching_pull_completion
                    || probe_confirms_absent
                    || (!coupled_destructive_pull && confirmed_after_start);
                if may_release {
                    self.active_drive_sync_id = None;
                    self.active_drive_sync_operation_id = None;
                    self.active_drive_sync_transport_lost = false;
                    self.active_drive_sync_recovery_epoch = None;
                    self.active_drive_sync_confirmed_event = None;
                    self.active_drive_sync_observed_competing = false;
                    self.active_drive_sync_pending_probe_generation = None;
                    self.active_drive_sync_delayed_busy_probe_event = None;
                    self.prune_stale_deferred_drive_status();
                } else if same_session
                    && !drive_state.in_flight
                    && !coupled_destructive_pull
                    && sync_floor_ok
                    && self.active_drive_sync_observed_competing
                    && self.active_drive_sync_pending_probe_generation
                        != Some(self.resume_generation)
                {
                    schedule_sync_competing_followup = true;
                }
            }
        }
        let Some(pending) = &self.pending_destructive_pull else {
            if schedule_sync_competing_followup && self.connected() {
                self.request_drive_sync_status_snapshot(Some(session_id), window, cx);
            } else if !self.active_drive_sync_transport_lost {
                self.last_drive_sync_status_probe_epoch = None;
            }
            return;
        };
        let same_session = pending
            .session_id
            .as_deref()
            .is_none_or(|expected| expected == session_id);
        let same_path_by_path = |actual: &Path| {
            pending.path.as_deref().is_some_and(|expected| {
                crate::workspace::same_notebook_path(Some(actual), expected)
            }) || pending.server_path.as_deref().is_some_and(|expected| {
                crate::workspace::same_notebook_path(Some(actual), expected)
            })
        };
        let same_path = match (path, path_digest) {
            (Some(actual), Some(digest)) => {
                same_path_by_path(actual) || self.pending_pull_matches_path_digest(pending, digest)
            }
            (Some(actual), None) => same_path_by_path(actual),
            (None, Some(digest)) => self.pending_pull_matches_path_digest(pending, digest),
            (None, None) => pending.path.is_none() && pending.server_path.is_none(),
        };
        if !same_session || !same_path {
            self.pending_destructive_pull = None;
            if self.active_drive_sync_transport_lost {
                self.active_drive_sync_id = None;
                self.active_drive_sync_operation_id = None;
                self.active_drive_sync_transport_lost = false;
                self.active_drive_sync_recovery_epoch = None;
                self.active_drive_sync_confirmed_event = None;
                self.active_drive_sync_observed_competing = false;
                self.active_drive_sync_pending_probe_generation = None;
                self.active_drive_sync_delayed_busy_probe_event = None;
            }
            self.last_drive_sync_status_probe_epoch = None;
            self.prune_stale_deferred_drive_status();
            self.note_draft_sync(window, cx);
            self.drain_pending_replacements(window, cx);
            return;
        }
        // NEVER treat an unidentified (`operation_id: None`) in-flight op as confirmation
        // that our own pull is running — require an exact matching `operation_id`!
        let op_still_active = drive_state.in_flight
            && drive_state.operation_id.as_deref() == Some(pending.operation_id.as_str());
        if op_still_active {
            if let Some(ev) = source_event
                && let Some(pending) = self.pending_destructive_pull.as_mut()
            {
                pending.confirmed_started_at_event = Some(
                    pending
                        .confirmed_started_at_event
                        .map_or(ev, |prev| prev.max(ev)),
                );
            }
            return;
        }
        if drive_state.in_flight {
            // Competing or unidentified (`None`) op observed: record across the pull's entire
            // lifetime (BOTH before AND after transport failure is detected!).
            if let Some(pending) = self.pending_destructive_pull.as_mut() {
                pending.observed_competing_sync = true;
            }
            return;
        }
        if pending.disconnected {
            let matching_completion = drive_state
                .last_pull_outcome
                .as_ref()
                .is_some_and(|(op_id, _, _)| op_id == &pending.operation_id);
            let confirmed_floor_ok = source_event
                .zip(pending.confirmed_started_at_event)
                .is_none_or(|(ev, floor)| ev >= floor);
            let required_epoch = pending.recovery_epoch.unwrap_or(pending.initiated_epoch);
            let reconnect_proves_after_pending = matches!(
                source,
                DriveSyncReconcileSource::ReconnectedProjection { subscription_epoch }
                    if subscription_epoch > required_epoch
            );
            let probe_confirms_not_running = (source
                == DriveSyncReconcileSource::AuthoritativeProbe
                || reconnect_proves_after_pending)
                && !drive_state.in_flight
                && drive_state.operation_id.as_deref() != Some(pending.operation_id.as_str())
                && confirmed_floor_ok;
            // NEVER let an intermediate subscription event (`StreamEvent`) or an earlier queued
            // reconnect projection without a matching completion release a disconnected /
            // unconfirmed destructive pull!
            if !confirmed_floor_ok || (!matching_completion && !probe_confirms_not_running) {
                if confirmed_floor_ok
                    && !drive_state.in_flight
                    && pending.observed_competing_sync
                    && self.connected()
                    && pending.pending_status_probe_generation != Some(self.resume_generation)
                {
                    self.request_drive_sync_status_snapshot(Some(session_id), window, cx);
                }
                return;
            }
            let pending = self.pending_destructive_pull.take().expect("pending pull");
            if self.message.as_deref() == Some("Confirming Google Drive pull status…") {
                self.message = None;
            }
            if self.active_drive_sync_transport_lost
                && self.active_drive_sync_operation_id.as_deref()
                    == Some(pending.operation_id.as_str())
            {
                self.active_drive_sync_id = None;
                self.active_drive_sync_operation_id = None;
                self.active_drive_sync_transport_lost = false;
                self.active_drive_sync_recovery_epoch = None;
                self.active_drive_sync_confirmed_event = None;
                self.active_drive_sync_observed_competing = false;
                self.active_drive_sync_pending_probe_generation = None;
                self.active_drive_sync_delayed_busy_probe_event = None;
            }
            if !self.active_drive_sync_transport_lost {
                self.last_drive_sync_status_probe_epoch = None;
            }
            self.prune_stale_deferred_drive_status();
            // Discard captured drafts ONLY when the server explicitly confirms our matching
            // `operation_id` committed AND `discard_drafts == true`. NEVER infer commit from
            // `drive_sync_failed`, conflict commits (`discard_drafts == false`), or mismatched IDs!
            let confirmed_discard_drafts = drive_state.last_pull_outcome.as_ref().is_some_and(
                |(op_id, committed, discard_drafts)| {
                    op_id == &pending.operation_id && *committed && *discard_drafts
                },
            );
            if confirmed_discard_drafts {
                self.discard_local_drafts_after_pull(&pending.drafts, window, cx);
            } else {
                self.note_draft_sync(window, cx);
            }
            self.drain_pending_replacements(window, cx);
        }
    }

    fn reconcile_local_drive_meta(&mut self, state: &mut Snapshot, change_kind: Option<&str>) {
        if self.remote.is_some() {
            self.pending_local_drive_meta = None;
            return;
        }
        let Some((pushed_path, pushed_meta)) = &self.pending_local_drive_meta else {
            return;
        };
        if !crate::workspace::same_notebook_path(state.path.as_deref(), pushed_path) {
            self.pending_local_drive_meta = None;
            return;
        }
        if state
            .drive
            .as_ref()
            .is_some_and(|drive| drive.file_id == pushed_meta.file_id)
        {
            self.pending_local_drive_meta = None;
            return;
        }
        let dirty = state.dirty() || self.has_draft();
        if let Some(disk_meta) = turbobook::drive::status_for_path(pushed_path, dirty) {
            if disk_meta.file_id != pushed_meta.file_id {
                self.pending_local_drive_meta = None;
                if state
                    .drive
                    .as_ref()
                    .is_none_or(|drive| drive.file_id != disk_meta.file_id)
                {
                    state.drive = Some(disk_meta);
                }
                return;
            }
            let mut preserved = disk_meta;
            if preserved.state == turbobook::drive::DriveSyncState::Synced && dirty {
                preserved.state = turbobook::drive::DriveSyncState::Dirty;
            }
            state.drive = Some(preserved);
            return;
        }
        if matches!(change_kind, Some("drive_synced")) {
            self.pending_local_drive_meta = None;
            return;
        }
        let mut preserved = pushed_meta.clone();
        if preserved.state == turbobook::drive::DriveSyncState::Synced && dirty {
            preserved.state = turbobook::drive::DriveSyncState::Dirty;
        }
        state.drive = Some(preserved);
    }

    #[cfg(test)]
    fn project(&mut self, projection: Projection, window: &mut Window, cx: &mut Context<Self>) {
        self.project_with_reconnect_at_epoch(
            projection,
            false,
            crate::connection::next_subscription_epoch(),
            window,
            cx,
        );
    }

    fn project_with_reconnect_at_epoch(
        &mut self,
        projection: Projection,
        reconnected: bool,
        subscription_epoch: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next_kernel_generation = state_kernel_generation(&projection.state);
        let next_drive_sync = DriveSyncServerState::from_session_state(&projection.state);
        self.apply_projection_with_state_flags_at_epoch(
            projection,
            next_kernel_generation,
            next_drive_sync,
            reconnected,
            subscription_epoch,
            window,
            cx,
        );
    }

    #[cfg(test)]
    pub(crate) fn apply_projection_with_kernel_generation(
        &mut self,
        projection: Projection,
        next_kernel_generation: u64,
        reconnected: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next_drive_sync = DriveSyncServerState::from_session_state(&projection.state);
        self.apply_projection_with_state_flags_at_epoch(
            projection,
            next_kernel_generation,
            next_drive_sync,
            reconnected,
            crate::connection::next_subscription_epoch(),
            window,
            cx,
        );
    }

    #[cfg(test)]
    pub(crate) fn apply_projection_with_state_flags(
        &mut self,
        projection: Projection,
        next_kernel_generation: u64,
        next_drive_sync: DriveSyncServerState,
        reconnected: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_projection_with_state_flags_at_epoch(
            projection,
            next_kernel_generation,
            next_drive_sync,
            reconnected,
            crate::connection::next_subscription_epoch(),
            window,
            cx,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_projection_with_state_flags_at_epoch(
        &mut self,
        projection: Projection,
        next_kernel_generation: u64,
        next_drive_sync: DriveSyncServerState,
        reconnected: bool,
        subscription_epoch: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let first = self.state.is_none();
        let switching_session = self
            .state
            .as_ref()
            .is_some_and(|old| old.id != projection.cursor.session);
        let new_session = first || switching_session;
        if !new_session
            && self
                .state
                .as_ref()
                .is_some_and(|old| projection.cursor.sequence < old.event)
        {
            return;
        }
        let projection_sequence = projection.cursor.sequence;
        let kernel_changed = !new_session
            && self
                .kernel_generation
                .is_some_and(|prev| prev != next_kernel_generation);
        self.kernel_generation = Some(next_kernel_generation);
        if new_session {
            self.last_kernel_generation_event = projection_sequence;
            self.last_drive_sync_state_event = projection_sequence;
        } else {
            self.last_kernel_generation_event =
                self.last_kernel_generation_event.max(projection_sequence);
        }
        self.connecting = false;
        let stale_reconnect_for_drive_probe = reconnected
            && !new_session
            && self.has_pending_drive_recovery_newer_than(subscription_epoch);
        // Validate any deferred Drive status reconciliation against the active pull/sync
        // `(operation_id, recovery_epoch, resume_generation)` BEFORE bumping `resume_generation`!
        let completed_replay_probe_idle = !new_session
            && self
                .pending_resumed_widget_replay
                .as_ref()
                .is_some_and(|r| {
                    r.session_id == projection.cursor.session
                        && r.target_sequence
                            .is_some_and(|target| projection_sequence >= target)
                        && r.reconcile_pull_on_catchup
                            .as_ref()
                            .is_some_and(|deferred| {
                                !deferred.drive_state.in_flight
                                    && self.deferred_drive_status_matches_active(deferred)
                            })
                });
        if new_session || (reconnected && !stale_reconnect_for_drive_probe) {
            self.resume_generation = self.resume_generation.wrapping_add(1);
        }
        let completed_resumed_replay = !new_session
            && self
                .pending_resumed_widget_replay
                .as_ref()
                .is_some_and(|r| {
                    r.session_id == projection.cursor.session
                        && r.target_sequence
                            .is_none_or(|target| projection_sequence >= target)
                });
        let completed_replay_state = if new_session
            || self
                .pending_resumed_widget_replay
                .as_ref()
                .is_some_and(|r| {
                    r.session_id != projection.cursor.session
                        || r.target_sequence
                            .is_none_or(|target| projection_sequence >= target)
                }) {
            self.pending_resumed_widget_replay.take()
        } else {
            None
        };
        let _ = completed_replay_state;
        if new_session
            || (reconnected && !stale_reconnect_for_drive_probe)
            || completed_resumed_replay
        {
            self.clear_status_probe_recovery_state();
        }
        let previous_cell_output_owners: HashMap<String, OutputOwner> = self
            .cell_outputs
            .iter()
            .map(|(cell_id, range)| (cell_id.clone(), range.owner.clone()))
            .collect();
        let previous_cell_latest_runs: HashMap<String, String> = self
            .runs_by_cell
            .iter()
            .filter_map(|(cell_id, runs)| {
                runs.latest
                    .as_ref()
                    .map(|run_id| (cell_id.clone(), run_id.clone()))
            })
            .collect();
        let previous_pull_outcome = self.last_observed_drive_pull_outcome.clone();
        let previous_cell_output_counts: HashMap<OutputOwner, usize> = self
            .cell_outputs
            .values()
            .map(|range| (range.owner.clone(), range.count))
            .collect();
        let previous_run_output_counts: HashMap<OutputOwner, usize> = self
            .runs
            .values()
            .map(|view| (view.outputs.owner.clone(), view.outputs.count))
            .collect();
        self.runs.clear();
        self.run_kernel_generations.clear();
        self.scratch_count = 0;
        self.activity_rows.clear();
        self.runs_by_cell.clear();
        self.cell_outputs.clear();
        let live_cell_states: HashMap<&str, &turbobook::protocol::CellState> = projection
            .cells
            .iter()
            .map(|cell| (cell.id.as_str(), cell))
            .collect();
        let live_cell_owners: HashMap<&str, (OutputOwner, usize)> = projection
            .cells
            .iter()
            .filter(|cell| cell.outputs.count > 0)
            .map(|cell| {
                (
                    cell.id.as_str(),
                    (cell.outputs.owner.clone(), cell.outputs.count),
                )
            })
            .collect();
        let active_run_id = projection.state.active.as_deref();
        // `projection.runs` is ordered oldest-first, matching `upsert_run`: only the single
        // latest completed run per cell can produce that cell's current displayed result.
        let mut latest_completed_run_by_cell: HashMap<&str, &RunState> = HashMap::new();
        for run in &projection.runs {
            if let Some(cell_id) = run.cell.as_deref()
                && run.started
                && run.outcome.is_some()
            {
                latest_completed_run_by_cell.insert(cell_id, run);
            }
        }
        let mut live_run_owners: HashMap<&OutputOwner, usize> = HashMap::new();
        for run in &projection.runs {
            if run.outputs.count == 0 {
                continue;
            }
            let keep = match run.cell.as_deref() {
                // Retain independent scratch runs separately.
                None => true,
                Some(cell_id) => {
                    let Some(cell) = live_cell_states.get(cell_id) else {
                        continue;
                    };
                    // Retain active cell run separately.
                    if active_run_id == Some(run.id.as_str()) {
                        true
                    } else {
                        // Retain ONLY the single latest completed producing run for this cell.
                        latest_completed_run_by_cell
                            .get(cell_id)
                            .is_some_and(|latest| latest.id == run.id)
                            && !cell.previous_session
                            && cell.outputs.count > 0
                            && cell.result_revision.is_some()
                            && cell.result_revision == run.revision
                            && (cell.result_actor.is_none()
                                || cell
                                    .result_actor
                                    .as_ref()
                                    .is_some_and(|actor| actor.id == run.actor.id))
                    }
                }
            };
            if keep {
                live_run_owners.insert(&run.outputs.owner, run.outputs.count);
            }
        }
        self.outputs.clear();
        self.output_lru.clear();
        self.cached_output_bytes = 0;
        self.stream_lines.clear();
        self.stream_text.clear();
        let mut changed_owners: HashSet<OutputOwner> = HashSet::new();
        if new_session {
            self.active_drive_sync_id = None;
            self.active_drive_sync_operation_id = None;
            self.active_drive_sync_transport_lost = false;
            self.active_drive_sync_recovery_epoch = None;
            self.active_drive_sync_confirmed_event = None;
            self.active_drive_sync_observed_competing = false;
            self.active_drive_sync_pending_probe_generation = None;
            self.active_drive_sync_delayed_busy_probe_event = None;
            self.last_drive_sync_status_probe_epoch = None;
            self.pending_destructive_pull = None;
            self.server_drive_sync_in_flight = next_drive_sync.in_flight;
            self.last_observed_drive_pull_outcome = next_drive_sync.last_pull_outcome.clone();
            self.pending_local_drive_meta = None;
            self.detached_cell_runs.clear();
            self.expired_run_outputs.clear();
            self.widgets.clear();
            if switching_session {
                self.reset_widget_client_identity();
            }
            self.widget_owners.clear();
            self.pending_reconnect_widget_owners.clear();
            self.unverified_widget_owners.clear();
            self.unverified_output_retry_attempts.clear();
            self.pending_reconnect_widget_flush = false;
            self.colab_forms.clear_all();
            self.stdin_input = None;
            self.controls = keys::Controls::default();
            self.variables_panel.reset();
        } else {
            if kernel_changed {
                self.reset_kernel_widgets();
            } else {
                // Reconcile surviving widgets across same-session snapshots/reloads even if a
                // cell's OutputOwner generation or a surviving run's output count changed,
                // updating stored cell owners while tracking any changed owners so reconnect
                // retries wait for output hydration to verify the widget still exists.
                self.widget_owners.retain(|_, owners| {
                    let mut updated = HashSet::with_capacity(owners.len());
                    for owner in owners.iter() {
                        match owner {
                            OutputOwner::Cell { id, .. } => {
                                if let Some((current_owner, current_count)) =
                                    live_cell_owners.get(id.as_str())
                                {
                                    let count_changed = previous_cell_output_counts
                                        .get(current_owner)
                                        .is_some_and(|prev| prev != current_count);
                                    if current_owner != owner || count_changed {
                                        changed_owners.insert(current_owner.clone());
                                    }
                                    updated.insert(current_owner.clone());
                                }
                            }
                            OutputOwner::Run { .. } => {
                                if let Some(current_count) = live_run_owners.get(owner) {
                                    let count_changed = previous_run_output_counts
                                        .get(owner)
                                        .is_some_and(|prev| prev != current_count);
                                    if count_changed {
                                        changed_owners.insert(owner.clone());
                                    }
                                    updated.insert(owner.clone());
                                }
                            }
                        }
                    }
                    *owners = updated;
                    !owners.is_empty()
                });
                let keep_widgets: HashSet<String> = self.widget_owners.keys().cloned().collect();
                self.widgets.retain_ids(&keep_widgets);
                let migrate_owner_set = |set: &mut HashSet<OutputOwner>| {
                    let prev = std::mem::take(set);
                    for owner in prev {
                        match &owner {
                            OutputOwner::Cell { id, .. } => {
                                if let Some((current_owner, _)) = live_cell_owners.get(id.as_str())
                                {
                                    set.insert(current_owner.clone());
                                }
                            }
                            OutputOwner::Run { .. } => {
                                if live_run_owners.contains_key(&owner) {
                                    set.insert(owner);
                                }
                            }
                        }
                    }
                };
                migrate_owner_set(&mut self.pending_reconnect_widget_owners);
                migrate_owner_set(&mut self.unverified_widget_owners);
                self.pending_reconnect_widget_owners
                    .extend(changed_owners.iter().cloned());
                for owner in &changed_owners {
                    self.unverified_widget_owners.remove(owner);
                }
                self.unverified_output_retry_attempts.retain(|owner, _| {
                    self.unverified_widget_owners.contains(owner)
                        || self.pending_reconnect_widget_owners.contains(owner)
                });
            }
            let live_cells: HashSet<&str> =
                projection.cells.iter().map(|c| c.id.as_str()).collect();
            if let Some(old_state) = &self.state {
                for old_cell in &old_state.cells {
                    if !live_cells.contains(old_cell.id.as_str()) {
                        self.colab_forms.clear_cell(&old_cell.id);
                    }
                }
            }
            // Leave `self.stdin_input` intact here so `receive()` reconciles it by
            // `(prompt.run, prompt.sequence)` and preserves typed stdin text when unchanged.
            self.variables_panel.invalidate();
        }
        self.plot_lightbox = None;
        self.plot_lightbox_return_focus = None;
        self.lsp.clear_popups();
        // Defense-in-depth (F5): when a same-session Projection replaces a cell's outputs
        // with an empty result (`outputs.count == 0`) while its output generation advanced
        // (or a Drive pull committed) and NO new run finished for that cell, detach the
        // historical in-session run ID so it cannot re-attach to the empty restored cell
        // even if `(result_revision, result_actor)` happen to match an earlier run.
        if !new_session {
            let drive_pull_committed =
                next_drive_sync
                    .last_pull_outcome
                    .as_ref()
                    .is_some_and(|(op, committed, _)| {
                        *committed && previous_pull_outcome.as_ref().map(|(p, _, _)| p) != Some(op)
                    });
            for cell in &projection.cells {
                if cell.outputs.count != 0 {
                    continue;
                }
                let Some(next_latest) = latest_completed_run_by_cell
                    .get(cell.id.as_str())
                    .map(|run| run.id.as_str())
                else {
                    continue;
                };
                let same_historical_run =
                    previous_cell_latest_runs.get(&cell.id).map(String::as_str)
                        == Some(next_latest);
                let output_gen_advanced = previous_cell_output_owners
                    .get(&cell.id)
                    .is_some_and(|prev_owner| prev_owner != &cell.outputs.owner);
                if (output_gen_advanced && same_historical_run) || drive_pull_committed {
                    self.detached_cell_runs
                        .entry(cell.id.clone())
                        .or_default()
                        .insert(next_latest.to_owned());
                }
            }
        }
        for run in projection.runs {
            self.upsert_run(run, false);
        }
        self.activity_scroll.reset(self.activity_rows.len());
        let mut cells = Vec::with_capacity(projection.cells.len());
        for cell in projection.cells {
            self.cell_outputs
                .insert(cell.id.clone(), cell.outputs.clone());
            cells.push(cell.into_cell(Vec::new()));
        }
        if !new_session {
            self.detached_cell_runs.retain(|cell_id, run_ids| {
                run_ids.retain(|run_id| self.runs.contains_key(run_id));
                self.cell_outputs.contains_key(cell_id) && !run_ids.is_empty()
            });
        }
        let projection_session = projection.cursor.session.clone();
        let projection_path = projection.state.path.clone();
        self.receive_with_state_flags(
            projection.state.into_snapshot(&projection.cursor, cells),
            next_kernel_generation,
            next_drive_sync.clone(),
            window,
            cx,
        );
        if !new_session {
            let projection_reconcile_source = if completed_replay_probe_idle
                || self.pending_destructive_pull.as_ref().is_some_and(|p| {
                    p.confirmed_started_at_event
                        .is_some_and(|start| projection_sequence > start)
                })
                || self
                    .active_drive_sync_confirmed_event
                    .is_some_and(|start| projection_sequence > start)
            {
                DriveSyncReconcileSource::AuthoritativeProbe
            } else if reconnected {
                DriveSyncReconcileSource::ReconnectedProjection { subscription_epoch }
            } else {
                DriveSyncReconcileSource::StreamEvent
            };
            self.reconcile_drive_sync_in_flight(
                &projection_session,
                projection_path.as_deref(),
                None,
                Some(projection_sequence),
                &next_drive_sync,
                projection_reconcile_source,
                window,
                cx,
            );
            // If a non-reconnected same-session Projection (e.g. manual reconnect) still retains
            // an unresolved disconnected pull while server state is idle and no post-recovery
            // status probe has been sent yet, issue a compact Request::Status probe so Run/Save
            // cannot stay blocked indefinitely.
            if !reconnected
                && !next_drive_sync.in_flight
                && self.connected()
                && self.pending_resumed_widget_replay.is_none()
                && self.pending_destructive_pull.as_ref().is_some_and(|p| {
                    p.disconnected
                        && p.pending_status_probe_generation != Some(self.resume_generation)
                        && self
                            .last_drive_sync_status_probe_epoch
                            .is_none_or(|e| e <= p.recovery_epoch.unwrap_or(p.initiated_epoch))
                })
            {
                self.request_drive_sync_status_snapshot(Some(&projection_session), window, cx);
            }
        }
        let needs_reconnect_flush = self.widgets.take_needs_reconnect_flush();
        if !new_session
            && !kernel_changed
            && (reconnected
                || completed_resumed_replay
                || needs_reconnect_flush
                || !self.unverified_widget_owners.is_empty())
        {
            if reconnected {
                self.agent_ssh_reconnected(cx);
                self.retry_failed_experiment_history(window, cx);
            }
            self.pending_reconnect_widget_flush = true;
            let owners_to_hydrate: Vec<OutputOwner> = self
                .pending_reconnect_widget_owners
                .iter()
                .chain(self.unverified_widget_owners.iter())
                .cloned()
                .collect();
            for owner in owners_to_hydrate {
                if let Some(range) = self.output_range_for_owner(&owner) {
                    self.hydrate_output(&range, window, cx);
                }
            }
            self.try_flush_verified_reconnect_widgets(window, cx);
        } else if !new_session && !kernel_changed && self.pending_reconnect_widget_flush {
            for owner in &changed_owners {
                if let Some(range) = self.output_range_for_owner(owner) {
                    self.hydrate_output(&range, window, cx);
                }
            }
            self.try_flush_verified_reconnect_widgets(window, cx);
        }
        self.refresh_experiment_history(window, cx);
        self.note_draft_sync(window, cx);
        self.load_edit_index(new_session, window, cx);
        self.refresh_reviews(window, cx);
        if first {
            self.enter_first_editable(window, cx);
        }
        self.refresh_branches(window, cx);
        self.inspect_checkpoint_variables(window, cx);
        self.finish_agent_navigation(window, cx);
        if new_session {
            self.maybe_recover(window, cx);
        } else if self.recovering
            && self
                .state
                .as_ref()
                .is_some_and(|state| !state.recovery_available)
        {
            self.recovering = false;
            self.choose_recovered_draft(0, window, cx);
        }
        self.finish_published(window, cx);
        self.finish_block(window, cx);
        self.maybe_refresh_variables(window, cx);
        self.schedule_lsp_sync(window, cx);
    }

    fn apply(
        &mut self,
        change: SessionChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let next_kernel_generation = change.state.as_ref().map(state_kernel_generation);
        let next_drive_sync = change
            .state
            .as_ref()
            .map(DriveSyncServerState::from_session_state);
        self.apply_change_with_state_flags(
            change,
            next_kernel_generation,
            next_drive_sync,
            window,
            cx,
        )
    }

    #[cfg(test)]
    pub(crate) fn apply_change_with_kernel_generation(
        &mut self,
        change: SessionChange,
        next_kernel_generation: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let next_drive_sync = change
            .state
            .as_ref()
            .map(DriveSyncServerState::from_session_state);
        self.apply_change_with_state_flags(
            change,
            next_kernel_generation,
            next_drive_sync,
            window,
            cx,
        )
    }

    pub(crate) fn apply_change_with_state_flags(
        &mut self,
        change: SessionChange,
        next_kernel_generation: Option<u64>,
        next_drive_sync: Option<DriveSyncServerState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(mut state) = self.state.take() else {
            return false;
        };
        if change.cursor.session != state.id || change.cursor.sequence <= state.event {
            self.state = Some(state);
            return false;
        }
        let change_sequence = change.cursor.sequence;
        let change_kind = change.kind.clone();
        if matches!(
            change.kind.as_str(),
            "review_requested"
                | "review_closed"
                | "kernel_restarted"
                | "worker_lost"
                | "backend_switched"
        ) {
            self.refresh_reviews(window, cx);
        }
        if let Some(next_gen) = next_kernel_generation {
            self.last_kernel_generation_event =
                self.last_kernel_generation_event.max(change_sequence);
            self.sync_kernel_generation(next_gen);
        } else if matches!(
            change.kind.as_str(),
            "kernel_restarted" | "worker_lost" | "backend_switched"
        ) {
            self.reset_kernel_widgets();
        }
        if change.kind == turbobook::branches::CATALOG_CHANGED {
            self.refresh_branches(window, cx);
        }
        let mut redraw = change.edit.is_some() || change.cell.is_some();
        if let Some(edit) = change.edit {
            self.record_edit(edit);
        }
        let mut topology_changed = false;
        let mut source_changed = false;
        let mut moved_active = false;
        let mut changed_rows = HashSet::new();
        let mut output_changed = None;
        let mut reconnect_hydrate_ranges = Vec::new();
        let mut removed_unverified_owner = false;
        let drive_pull_committed_change = next_drive_sync
            .as_ref()
            .and_then(|ds| ds.last_pull_outcome.as_ref())
            .is_some_and(|(op, committed, _)| {
                *committed
                    && self
                        .last_observed_drive_pull_outcome
                        .as_ref()
                        .map(|(p, _, _)| p)
                        != Some(op)
            });
        let run_finished_cell_id: Option<String> = match &change.run {
            Some(RunChange::Upsert { run }) if run.outcome.is_some() => run.cell.clone(),
            _ => None,
        };
        if let Some(cell) = change.cell {
            match cell {
                CellChange::Upsert { index, cell } => {
                    let id = cell.id.clone();
                    let replaced = self.cell_outputs.insert(id.clone(), cell.outputs.clone());
                    let output_gen_advanced = replaced
                        .as_ref()
                        .is_some_and(|old| old.owner != cell.outputs.owner);
                    if let Some(old) = replaced
                        && old.owner != cell.outputs.owner
                    {
                        let awaiting_reconnect = self.pending_reconnect_widget_flush
                            || self.pending_resumed_widget_replay.is_some()
                            || self.unverified_widget_owners.contains(&old.owner);
                        let tracked_for_old = awaiting_reconnect
                            && cell.outputs.count > 0
                            && self
                                .widget_owners
                                .values()
                                .any(|owners| owners.contains(&old.owner));
                        if tracked_for_old {
                            for owners in self.widget_owners.values_mut() {
                                if owners.remove(&old.owner) {
                                    owners.insert(cell.outputs.owner.clone());
                                }
                            }
                            self.pending_reconnect_widget_owners.remove(&old.owner);
                            self.unverified_widget_owners.remove(&old.owner);
                            self.unverified_output_retry_attempts.remove(&old.owner);
                            self.pending_reconnect_widget_owners
                                .insert(cell.outputs.owner.clone());
                            self.evict_cached_output(&old.owner);
                            reconnect_hydrate_ranges.push(cell.outputs.clone());
                        } else {
                            removed_unverified_owner |=
                                self.pending_reconnect_widget_owners.remove(&old.owner);
                            removed_unverified_owner |=
                                self.unverified_widget_owners.remove(&old.owner);
                            self.unverified_output_retry_attempts.remove(&old.owner);
                            self.remove_cached_output(&old.owner);
                        }
                    }
                    if cell.outputs.count == 0 {
                        let run_just_finished_for_cell = change_kind == "run_finished"
                            || run_finished_cell_id.as_deref() == Some(id.as_str());
                        let cell_owner = cell.outputs.owner.clone();
                        removed_unverified_owner |=
                            self.pending_reconnect_widget_owners.remove(&cell_owner);
                        removed_unverified_owner |=
                            self.unverified_widget_owners.remove(&cell_owner);
                        self.unverified_output_retry_attempts.remove(&cell_owner);
                        self.remove_cached_output(&cell_owner);
                        let cell_run_ids: Vec<String> = self
                            .runs
                            .iter()
                            .filter(|(_, view)| {
                                view.run.cell.as_deref() == Some(id.as_str())
                                    && view.run.outcome.is_some()
                            })
                            .map(|(run_id, _)| run_id.clone())
                            .collect();
                        if !run_just_finished_for_cell
                            && (output_gen_advanced
                                || drive_pull_committed_change
                                || matches!(
                                    change_kind.as_str(),
                                    "drive_sync_completed" | "reloaded"
                                ))
                            && !cell_run_ids.is_empty()
                        {
                            self.detached_cell_runs
                                .entry(id.clone())
                                .or_default()
                                .extend(cell_run_ids.iter().cloned());
                        }
                        for run_id in cell_run_ids {
                            let run_owner = OutputOwner::Run { id: run_id };
                            removed_unverified_owner |=
                                self.pending_reconnect_widget_owners.remove(&run_owner);
                            removed_unverified_owner |=
                                self.unverified_widget_owners.remove(&run_owner);
                            self.unverified_output_retry_attempts.remove(&run_owner);
                            if self.outputs.contains_key(&run_owner)
                                && !self.output_owner_pinned(&run_owner, window)
                            {
                                self.remove_cached_output(&run_owner);
                            } else {
                                self.prune_widget_owner_references(&run_owner);
                                self.downgrade_cached_widgets_for_owner(&run_owner);
                            }
                        }
                    }
                    let cell = cell.into_cell(Vec::new());
                    self.sync_field(&cell, window, cx);
                    self.sync_cell_collapse(&cell);
                    if let Some(current) = state.cells.get_mut(index).filter(|old| old.id == id) {
                        source_changed = current.revision != cell.revision
                            || current.kind != cell.kind
                            || current.source != cell.source;
                        *current = cell;
                        changed_rows.insert(id);
                    } else {
                        state.cells.insert(index.min(state.cells.len()), cell);
                        topology_changed = true;
                    }
                }
                CellChange::Delete { id } => {
                    self.collapsed_cells.remove(&id);
                    self.collapsed_outputs.remove(&id);
                    self.colab_forms.clear_cell(&id);
                    self.detached_cell_runs.remove(&id);
                    if let Some(output) = self.cell_outputs.remove(&id) {
                        removed_unverified_owner |=
                            self.pending_reconnect_widget_owners.remove(&output.owner);
                        removed_unverified_owner |=
                            self.unverified_widget_owners.remove(&output.owner);
                        self.unverified_output_retry_attempts.remove(&output.owner);
                        self.remove_cached_output(&output.owner);
                    }
                    // Also prune any remaining `OutputOwner::Cell { id, .. }` generations and
                    // EVERY `OutputOwner::Run { id: run_id }` belonging to the deleted cell so
                    // deleted-cell run widgets cannot survive incremental resume or retry!
                    let extra_cell_owners: Vec<OutputOwner> = self
                        .widget_owners
                        .values()
                        .flatten()
                        .chain(self.pending_reconnect_widget_owners.iter())
                        .chain(self.unverified_widget_owners.iter())
                        .filter(|owner| matches!(owner, OutputOwner::Cell { id: cid, .. } if cid == &id))
                        .cloned()
                        .collect();
                    for cell_owner in extra_cell_owners {
                        removed_unverified_owner |=
                            self.pending_reconnect_widget_owners.remove(&cell_owner);
                        removed_unverified_owner |=
                            self.unverified_widget_owners.remove(&cell_owner);
                        self.unverified_output_retry_attempts.remove(&cell_owner);
                        self.remove_cached_output(&cell_owner);
                    }
                    let deleted_run_ids: Vec<String> = self
                        .runs
                        .iter()
                        .filter(|(_, view)| view.run.cell.as_deref() == Some(id.as_str()))
                        .map(|(run_id, _)| run_id.clone())
                        .collect();
                    self.runs_by_cell.remove(&id);
                    for run_id in deleted_run_ids {
                        let run_owner = OutputOwner::Run { id: run_id };
                        removed_unverified_owner |=
                            self.pending_reconnect_widget_owners.remove(&run_owner);
                        removed_unverified_owner |=
                            self.unverified_widget_owners.remove(&run_owner);
                        self.unverified_output_retry_attempts.remove(&run_owner);
                        if self.outputs.contains_key(&run_owner)
                            && !self.output_owner_pinned(&run_owner, window)
                        {
                            self.remove_cached_output(&run_owner);
                        } else {
                            self.prune_widget_owner_references(&run_owner);
                            self.downgrade_cached_widgets_for_owner(&run_owner);
                        }
                    }
                    if let Some(index) = self.positions.get(&id).copied()
                        && state.cells.get(index).is_some_and(|cell| cell.id == id)
                    {
                        state.cells.remove(index);
                        self.retain_deleted_field(&id, window, cx);
                        topology_changed = true;
                    }
                }
                CellChange::Move { id, index } => {
                    if let Some(current) = self.positions.get(&id).copied()
                        && state.cells.get(current).is_some_and(|cell| cell.id == id)
                    {
                        let cell = state.cells.remove(current);
                        state.cells.insert(index.min(state.cells.len()), cell);
                        topology_changed = true;
                        moved_active = self.active == id;
                    }
                }
            }
        }
        if let Some(run) = change.run {
            match run {
                RunChange::Upsert { run } => {
                    redraw |=
                        run.cell.is_some() || self.activity || !self.runs.contains_key(&run.id);
                    changed_rows.extend(run.cell.clone());
                    if run.outcome.is_some() && self.should_refresh_branches() {
                        self.refresh_branches(window, cx);
                    }
                    let superseded = self.upsert_run(run, true);
                    if let Some(old_run_id) = superseded {
                        let old_owner = OutputOwner::Run { id: old_run_id };
                        removed_unverified_owner |=
                            self.pending_reconnect_widget_owners.remove(&old_owner);
                        removed_unverified_owner |=
                            self.unverified_widget_owners.remove(&old_owner);
                        self.unverified_output_retry_attempts.remove(&old_owner);
                        if self.outputs.contains_key(&old_owner)
                            && !self.output_owner_pinned(&old_owner, window)
                        {
                            self.remove_cached_output(&old_owner);
                        } else {
                            self.prune_widget_owner_references(&old_owner);
                        }
                    }
                }
                RunChange::Output { id, outputs } => {
                    if outputs.count == 0 {
                        removed_unverified_owner |=
                            self.pending_reconnect_widget_owners.remove(&outputs.owner);
                        removed_unverified_owner |=
                            self.unverified_widget_owners.remove(&outputs.owner);
                        self.unverified_output_retry_attempts.remove(&outputs.owner);
                    }
                    if let Some(view) = self.runs.get_mut(&id) {
                        view.outputs = outputs;
                        output_changed = Some(id);
                    }
                }
            }
        }
        let mut vars_generation_changed = false;
        if let Some(meta) = change.state {
            // Session Details, save and close read the current snapshot when invoked.
            // Only changes displayed in the notebook need a render here.
            vars_generation_changed = state.vars_generation != meta.vars_generation;
            let stdin_changed = state.stdin_prompt != meta.stdin_prompt;
            let telemetry_changed = state.kernel_rss_bytes != meta.kernel_rss_bytes
                || state.python_version != meta.python_version;
            redraw |= state.path != meta.path
                || (change.kind != "draft_changed" && state.python != meta.python)
                || (!self.has_draft() && state.dirty() != (meta.revision != meta.saved_revision))
                || state.active != meta.active
                || state.pending != meta.pending
                || state.pause != meta.pause
                || state.unknown_runs != meta.unknown_runs
                || state.recovery_available != meta.recovery_available
                || state.recovered_drafts.len() != meta.recovered_drafts.len()
                || state.backend != meta.backend
                || state.drive != meta.drive
                || next_drive_sync
                    .as_ref()
                    .is_some_and(|ds| ds.in_flight != self.server_drive_sync_in_flight)
                || stdin_changed
                || telemetry_changed;
            if state.pause != meta.pause {
                for pause in state.pause.iter().chain(&meta.pause) {
                    if let Some(run) = self.runs.get(&pause.run) {
                        changed_rows.extend(run.run.cell.clone());
                    }
                }
            }
            if stdin_changed {
                if let Some(prompt) = &meta.stdin_prompt {
                    if self
                        .stdin_input
                        .as_ref()
                        .is_some_and(|(run, seq, _)| *run != prompt.run || *seq != prompt.sequence)
                    {
                        self.stdin_input = None;
                    }
                } else {
                    self.stdin_input = None;
                }
                for prompt in state.stdin_prompt.iter().chain(&meta.stdin_prompt) {
                    if let Some(run) = self.runs.get(&prompt.run) {
                        changed_rows.extend(run.run.cell.clone());
                    }
                }
            }
            state = meta.into_snapshot(&change.cursor, state.cells);
            self.reconcile_local_drive_meta(&mut state, Some(change_kind.as_str()));
        } else {
            state.event = change.cursor.sequence;
        }
        let state_session_id = state.id.clone();
        let state_path = state.path.clone();
        let state_event = state.event;
        let path_changed = self.path != state.path;
        if path_changed {
            self.reset_experiment_history();
            self.set_state(state, window, cx);
            if self.uses_agent_project() {
                self.bind_project(window, cx);
            }
            self.refresh_experiment_history(window, cx);
        } else {
            self.state = Some(state);
        }
        if let Some(drive_state) = next_drive_sync {
            self.reconcile_drive_sync_in_flight(
                &state_session_id,
                state_path.as_deref(),
                None,
                Some(state_event),
                &drive_state,
                DriveSyncReconcileSource::StreamEvent,
                window,
                cx,
            );
        }
        for range in reconnect_hydrate_ranges {
            self.hydrate_output(&range, window, cx);
        }
        if topology_changed {
            self.reconcile_rows();
            if moved_active {
                let row = self.row(&self.active);
                if !self.row_visible(row) {
                    self.scroll.scroll_to(ListOffset {
                        item_ix: row,
                        offset_in_item: px(0.),
                    });
                }
            }
        }
        if source_changed || topology_changed || path_changed {
            self.agent_sources_changed(cx);
            self.schedule_lsp_sync(window, cx);
        }
        if vars_generation_changed {
            self.variables_panel.invalidate();
            self.maybe_refresh_variables(window, cx);
            self.inspect_checkpoint_variables(window, cx);
        }
        if let Some(id) = output_changed
            && !self.hydrate_visible_stream(&id, window, cx)
        {
            let run = &self.runs[&id].run;
            let cell_visible = run
                .cell
                .as_deref()
                .is_some_and(|cell| self.cell_maybe_visible(cell));
            redraw |= cell_visible
                || self.activity
                || self.reviewing_run(&id, window)
                || self.controls.inspecting(run);
            changed_rows.extend(run.cell.clone());
            self.remeasure_activity(&id);
        }
        for id in changed_rows {
            self.keep_position(&id);
            self.remeasure(&id);
        }
        self.finish_agent_navigation(window, cx);
        self.finish_published(window, cx);
        self.finish_block(window, cx);
        self.on_stream_change_for_resumed_replay(window, cx);
        if removed_unverified_owner {
            redraw = true;
            self.try_flush_verified_reconnect_widgets(window, cx);
        }
        redraw
    }

    fn upsert_run(&mut self, run: RunState, update_activity_scroll: bool) -> Option<String> {
        let kernel_generation = run_state_kernel_generation(&run);
        self.upsert_run_with_kernel_generation(run, update_activity_scroll, kernel_generation)
    }

    pub(crate) fn upsert_run_with_kernel_generation(
        &mut self,
        run: RunState,
        update_activity_scroll: bool,
        kernel_generation: Option<u64>,
    ) -> Option<String> {
        let id = run.id.clone();
        if kernel_generation.is_some() || !self.run_kernel_generations.contains_key(&id) {
            self.run_kernel_generations
                .insert(id.clone(), kernel_generation);
        }
        let previous = self.runs.get(&id).map(|view| &view.run);
        let waiting = !run.started && run.outcome.is_none();
        let previously_waiting = previous.is_some_and(|run| !run.started && run.outcome.is_none());
        let mut superseded = None;
        if let Some(cell) = &run.cell {
            let index = self.runs_by_cell.entry(cell.clone()).or_default();
            if waiting && !previously_waiting {
                index.waiting.push(id.clone());
            } else if previously_waiting && !waiting {
                index.waiting.retain(|waiting| waiting != &id);
            }
            if run.started
                && run.outcome.is_some()
                && previous.is_none_or(|run| run.outcome.is_none())
            {
                let prev_latest = index.latest.replace(id.clone());
                if prev_latest.as_deref() != Some(id.as_str()) {
                    superseded = prev_latest;
                }
            }
        } else if previous.is_none() {
            self.scratch_count += 1;
        }

        if previous.is_none() {
            self.activity_rows.push_front(id.clone());
            if update_activity_scroll {
                let top = self.activity_scroll.logical_scroll_top();
                self.activity_scroll.splice(0..0, 1);
                if top.item_ix == 0 && top.offset_in_item == px(0.) {
                    self.activity_scroll.scroll_to(top);
                }
            }
        } else {
            self.remeasure_activity(&id);
        }
        self.runs.insert(
            id,
            RunView {
                kind: run.actor.kind,
                outputs: run.outputs.clone(),
                run: run.into_run(Vec::new()),
            },
        );
        superseded
    }

    fn remeasure_activity(&self, id: &str) {
        if self.activity
            && let Some(index) = self.activity_rows.iter().position(|row| row == id)
        {
            self.activity_scroll.remeasure_items(index..index + 1);
        }
    }

    pub fn output(
        &mut self,
        range: &OutputRange,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> OutputView {
        if let OutputOwner::Run { id } = &range.owner
            && self.expired_run_outputs.contains(id)
        {
            return OutputView {
                values: Vec::new(),
                loading: false,
                error: Some(EXPIRED_RUN_OUTPUT_MESSAGE.into()),
            };
        }
        self.hydrate_output(range, window, cx);
        self.touch_output_lru(&range.owner);
        let entry = &self.outputs[&range.owner];
        OutputView {
            values: entry.values.clone(),
            loading: entry.error.is_none() && entry.received == 0 && range.count != 0,
            error: entry.error.clone(),
        }
    }

    fn touch_output_lru(&mut self, owner: &OutputOwner) {
        if let Some(pos) = self
            .output_lru
            .iter()
            .rposition(|existing| existing == owner)
        {
            if pos + 1 == self.output_lru.len() {
                return;
            }
            if let Some(moved) = self.output_lru.remove(pos) {
                self.output_lru.push_back(moved);
            }
        } else {
            self.output_lru.push_back(owner.clone());
        }
    }

    pub(crate) fn is_run_output_expired(&self, run_id: &str) -> bool {
        self.expired_run_outputs.contains(run_id)
    }

    #[cfg(test)]
    pub(super) fn output_owner_has_error(&self, owner: &OutputOwner) -> bool {
        self.outputs
            .get(owner)
            .is_some_and(|entry| entry.error.is_some())
    }

    pub(crate) fn cell_fallback_range_for_run(
        &self,
        cell_id: &str,
        run_id: &str,
    ) -> Option<OutputRange> {
        let view = self.runs.get(run_id)?;
        if view.run.outcome.is_none() || view.run.cell.as_deref() != Some(cell_id) {
            return None;
        }
        // Only reuse the retained cell result when `run_id` matches the cell's latest completed
        // run identity, not an earlier superseded run that happened to share the same revision.
        if self
            .runs_by_cell
            .get(cell_id)
            .and_then(|idx| idx.latest.as_deref())
            != Some(run_id)
        {
            return None;
        }
        if self
            .detached_cell_runs
            .get(cell_id)
            .is_some_and(|detached| detached.contains(run_id))
        {
            return None;
        }
        let cell = self.cell(cell_id)?;
        if cell.previous_session
            || cell.result_revision.is_none()
            || view.run.revision != cell.result_revision
            || !cell
                .result_actor
                .as_ref()
                .is_some_and(|actor| actor.id == view.run.actor)
        {
            return None;
        }
        self.cell_outputs
            .get(cell_id)
            .filter(|range| range.count > 0)
            .cloned()
    }

    /// Return the cell's latest completed run ONLY when it is the cell's current producing run
    /// (not from a previous session / Drive-replaced saved result, not explicitly cleared via
    /// `ClearOutputs` which clears `result_revision`/`result_actor`, matching `(result_revision,
    /// result_actor)`, and carrying at least one output — including post-run persistence/history
    /// errors appended to `run.outputs` even when the cell itself produced 0 normal outputs).
    pub(crate) fn current_matching_run_for_cell(&self, cell_id: &str) -> Option<&RunView> {
        let cell = self.cell(cell_id)?;
        if cell.kind == CellKind::Markdown {
            return None;
        }
        if cell.previous_session || cell.result_revision.is_none() {
            return None;
        }
        let latest_id = self.runs_by_cell.get(cell_id)?.latest.as_deref()?;
        if self
            .detached_cell_runs
            .get(cell_id)
            .is_some_and(|detached| detached.contains(latest_id))
        {
            return None;
        }
        let view = self.runs.get(latest_id)?;
        let matches_cell_result = view.run.outcome.is_some()
            && view.outputs.count > 0
            && view.run.revision == cell.result_revision
            && cell
                .result_actor
                .as_ref()
                .is_some_and(|actor| actor.id == view.run.actor);
        matches_cell_result.then_some(view)
    }

    /// Select the current displayed output range for a cell — shared between the notebook cell
    /// view and the result inspector (`Space`), so cleared outputs and Drive-pulled saved results
    /// NEVER fall back to historical runs!
    pub(crate) fn current_cell_output_range(&self, cell_id: &str) -> Option<OutputRange> {
        if self
            .cell(cell_id)
            .is_some_and(|cell| cell.kind == CellKind::Markdown)
        {
            return None;
        }
        let running = self.active_run(cell_id);
        let old_range = self
            .cell_outputs
            .get(cell_id)
            .filter(|r| r.count > 0)
            .cloned();
        let previous_result = running.is_some_and(|r| r.outputs.count == 0) && old_range.is_some();
        running
            .filter(|_| !previous_result)
            .or_else(|| {
                self.current_matching_run_for_cell(cell_id)
                    .filter(|view| running.is_none() && !self.is_run_output_expired(&view.run.id))
            })
            .map(|run| &run.outputs)
            .filter(|range| range.count > 0)
            .cloned()
            .or(old_range)
    }

    fn displayed_run_id_for_cell(&self, cell_id: &str) -> Option<&str> {
        if let Some(active_id) = self.state.as_ref().and_then(|s| s.active.as_deref())
            && self
                .runs
                .get(active_id)
                .is_some_and(|view| view.run.cell.as_deref() == Some(cell_id))
        {
            return Some(active_id);
        }
        self.current_matching_run_for_cell(cell_id)
            .filter(|view| !self.is_run_output_expired(&view.run.id))
            .map(|view| view.run.id.as_str())
    }

    fn remove_cached_output(&mut self, owner: &OutputOwner) {
        self.drop_cached_output(owner, true);
    }

    fn evict_cached_output(&mut self, owner: &OutputOwner) {
        self.drop_cached_output(owner, false);
    }

    pub(crate) fn output_owner_interactive_generation(
        &self,
        owner: &OutputOwner,
    ) -> Option<Option<u64>> {
        match owner {
            OutputOwner::Run { id } => {
                let view = self.runs.get(id)?;
                // If this run belongs to a notebook cell that has been deleted, keep static.
                if let Some(cell_id) = view.run.cell.as_deref()
                    && self.cell(cell_id).is_none()
                {
                    return None;
                }
                // For `OutputOwner::Run`, check ONLY the producing run's `kernel_generation`
                // against `self.kernel_generation` — NEVER block a live current-generation run
                // on `cell.previous_session` (the cell's old saved result still carries
                // `previous_session == true` until the live run completes).
                let run_gen = self.run_kernel_generations.get(id).copied().flatten();
                match (run_gen, self.kernel_generation) {
                    (Some(rg), Some(cur)) if rg == cur => Some(Some(rg)),
                    _ => None,
                }
            }
            OutputOwner::Cell { id, .. } => {
                let cell = self.cell(id)?;
                if cell.previous_session {
                    return None;
                }
                let matching_run_id = self
                    .runs_by_cell
                    .get(id)
                    .and_then(|idx| idx.latest.as_deref())
                    .filter(|run_id| {
                        self.runs.get(*run_id).is_some_and(|view| {
                            view.run.outcome.is_some()
                                && cell.result_revision.is_some()
                                && view.run.revision == cell.result_revision
                                && (cell.result_actor.is_none()
                                    || cell
                                        .result_actor
                                        .as_ref()
                                        .is_some_and(|actor| actor.id == view.run.actor))
                        })
                    })
                    .or_else(|| {
                        cell.result_revision?;
                        self.activity_rows.iter().find_map(|run_id| {
                            let view = self.runs.get(run_id)?;
                            (view.run.cell.as_deref() == Some(id)
                                && view.run.outcome.is_some()
                                && view.run.revision == cell.result_revision
                                && (cell.result_actor.is_none()
                                    || cell
                                        .result_actor
                                        .as_ref()
                                        .is_some_and(|actor| actor.id == view.run.actor)))
                            .then_some(run_id.as_str())
                        })
                    });
                if let Some(latest_id) = matching_run_id {
                    let run_gen = self
                        .run_kernel_generations
                        .get(latest_id)
                        .copied()
                        .flatten();
                    return match (run_gen, self.kernel_generation) {
                        (Some(rg), Some(cur)) if rg == cur => Some(Some(rg)),
                        _ => None,
                    };
                }
                // Keep `OutputOwner::Cell` static whenever its producing kernel generation cannot
                // be proved to match current `self.kernel_generation` (e.g. producing run aged out
                // before restart or output came from an unknown kernel generation).
                let loaded_gen = self
                    .outputs
                    .get(owner)
                    .and_then(|entry| entry.kernel_generation);
                match (loaded_gen, self.kernel_generation) {
                    (Some(loaded), Some(cur)) if loaded == cur => Some(Some(loaded)),
                    _ => None,
                }
            }
        }
    }

    fn drop_cached_output(&mut self, owner: &OutputOwner, prune_widgets: bool) {
        self.output_lru.retain(|existing| existing != owner);
        self.stream_lines.remove(owner);
        self.stream_text.remove(owner);
        let removed_widgets = if let Some(removed) = self.outputs.remove(owner) {
            self.cached_output_bytes = self
                .cached_output_bytes
                .saturating_sub(removed.estimated_bytes);
            removed.widget_ids
        } else {
            Vec::new()
        };
        if prune_widgets {
            let mut pruned_widgets = Vec::new();
            self.widget_owners.retain(|widget_id, owners| {
                owners.remove(owner);
                if owners.is_empty() {
                    pruned_widgets.push(widget_id.clone());
                    false
                } else {
                    true
                }
            });
            for widget_id in pruned_widgets {
                self.widgets.prune_id(&widget_id);
            }
            for widget_id in removed_widgets {
                if !self.widget_owners.contains_key(&widget_id)
                    && !self
                        .outputs
                        .values()
                        .any(|entry| entry.widget_ids.iter().any(|id| id == &widget_id))
                {
                    self.widgets.prune_id(&widget_id);
                }
            }
        } else {
            for widget_id in removed_widgets {
                let still_referenced = self
                    .outputs
                    .values()
                    .any(|entry| entry.widget_ids.iter().any(|id| id == &widget_id));
                if !still_referenced {
                    self.widgets.evict_render_cache(&widget_id);
                }
            }
        }
    }

    fn activity_fallback_output_owner(&self) -> Option<OutputOwner> {
        let run_id = self.shell.selected_run.as_deref()?;
        if !self.is_run_output_expired(run_id) {
            return None;
        }
        let cell_id = self.runs.get(run_id)?.run.cell.as_deref()?;
        self.cell_fallback_range_for_run(cell_id, run_id)
            .map(|range| range.owner)
    }

    fn output_owner_pinned(&self, owner: &OutputOwner, window: &Window) -> bool {
        let Some(entry) = self.outputs.get(owner) else {
            return false;
        };
        if entry.pending.is_some() {
            return true;
        }
        match owner {
            OutputOwner::Cell { id, .. } => {
                self.active == *id
                    || self.cell_within_overdraw(id)
                    || self.controls.inspecting_cell(id)
                    || self.activity_fallback_output_owner().as_ref() == Some(owner)
            }
            OutputOwner::Run { id } => {
                if self.shell.selected_run.as_deref() == Some(id.as_str())
                    || self.reviewing_run(id, window)
                {
                    return true;
                }
                let Some(view) = self.runs.get(id) else {
                    return false;
                };
                if view.run.outcome.is_none() {
                    return true;
                }
                let Some(cell_id) = view.run.cell.as_deref() else {
                    return false;
                };
                let is_displayed = self.displayed_run_id_for_cell(cell_id) == Some(id.as_str());
                if !is_displayed {
                    return false;
                }
                self.controls.inspecting_cell(cell_id)
                    || self.active == cell_id
                    || self.cell_within_overdraw(cell_id)
            }
        }
    }

    fn prune_output_cache(&mut self, window: &Window) {
        #[cfg(test)]
        let allow_evict = self.connected() || self.force_output_eviction;
        #[cfg(not(test))]
        let allow_evict = self.connected();
        if !allow_evict {
            return;
        }
        self.prune_output_cache_inner(window);
    }

    fn prune_output_cache_inner(&mut self, window: &Window) {
        while self.outputs.len() > MAX_CACHED_OUTPUT_OWNERS
            || self.cached_output_bytes > MAX_CACHED_OUTPUT_BYTES
        {
            let Some(victim) = self
                .output_lru
                .iter()
                .find(|owner| {
                    self.outputs.contains_key(*owner) && !self.output_owner_pinned(owner, window)
                })
                .cloned()
            else {
                break;
            };
            self.evict_cached_output(&victim);
        }
    }

    fn hydrate_visible_stream(
        &mut self,
        id: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.connected() {
            return false;
        }
        let Some(range) = self.visible_stream_range(id, window).cloned() else {
            return false;
        };
        self.hydrate_output(&range, window, cx);
        true
    }

    fn visible_stream_range(&self, id: &str, window: &Window) -> Option<&OutputRange> {
        let view = self.runs.get(id)?;
        let range = &view.outputs;
        let entry = self.outputs.get(&range.owner)?;
        if entry.error.is_some() || !matches!(entry.values.last(), Some(OutputItem::Stream(..))) {
            return None;
        }
        let shown_in_activity = self.activity
            && self.shell.selected_run.as_deref() == Some(id)
            && self.shell.tab == PaneTab::Activity
            && self.shell.pane_open;
        let shown_in_cell = self
            .state
            .as_ref()
            .and_then(|state| state.active.as_deref())
            == Some(id)
            && view
                .run
                .cell
                .as_ref()
                .and_then(|cell| self.positions.get(cell))
                .and_then(|&index| self.scroll.bounds_for_item(index))
                .is_some_and(|bounds| bounds.intersects(&self.scroll.viewport_bounds()));
        (shown_in_activity
            || shown_in_cell
            || self.reviewing_run(id, window)
            || self.controls.inspecting(&view.run))
        .then_some(range)
    }

    fn hydrate_output(&mut self, range: &OutputRange, window: &Window, cx: &mut Context<Self>) {
        if let OutputOwner::Run { id } = &range.owner
            && self.expired_run_outputs.contains(id)
        {
            return;
        }
        let interactive = self
            .output_owner_interactive_generation(&range.owner)
            .is_some();
        let entry = self.outputs.entry(range.owner.clone()).or_default();
        if entry.pending.is_none()
            && range.count > entry.requested
            && let Some(connection) = &self.connection
        {
            let start = entry.received;
            entry.requested = range.count;
            let token = Arc::new(());
            entry.pending = Some(token.clone());
            let client = connection.client();
            let output_range = range.clone();
            let task = cx.background_spawn(async move {
                (start..output_range.count)
                    .map(|index| {
                        client.fetch_output(&output_range, index).map(|output| {
                            if interactive {
                                PresentedOutput::prepare(output)
                            } else {
                                PresentedOutput::prepare_saved(output)
                            }
                        })
                    })
                    .collect::<Result<Vec<_>>>()
            });
            let owner = range.owner.clone();
            cx.spawn_in(window, async move |weak, cx| {
                let result = task.await;
                let _ = weak.update_in(cx, |this, window, cx| {
                    this.complete_output(&owner, &token, result, window, cx);
                });
            })
            .detach();
        }
    }

    fn cell_maybe_visible(&self, id: &str) -> bool {
        let viewport = self.scroll.viewport_bounds();
        if viewport.size.height <= px(0.) {
            return true;
        }
        self.positions
            .get(id)
            .and_then(|&index| self.scroll.bounds_for_item(index))
            .is_some_and(|bounds| bounds.intersects(&viewport))
    }

    fn protected_overdraw_row_range(&self) -> Option<std::ops::RangeInclusive<usize>> {
        let viewport = self.scroll.viewport_bounds();
        if viewport.size.height <= px(0.) || self.rows.is_empty() {
            return None;
        }
        let extended = gpui_kit::Bounds {
            origin: gpui_kit::point(viewport.origin.x, viewport.origin.y - LIST_OVERDRAW),
            size: gpui_kit::size(
                viewport.size.width,
                viewport.size.height + LIST_OVERDRAW * 2.,
            ),
        };
        let last_idx = self.rows.len().saturating_sub(1);
        let top_ix = self.scroll.logical_scroll_top().item_ix.min(last_idx);
        let mut first_visible: Option<usize> = None;
        let mut last_visible: Option<usize> = None;
        let mut last_in_extended: Option<usize> = None;
        let mut i = top_ix;
        while i <= last_idx {
            let Some(bounds) = self.scroll.bounds_for_item(i) else {
                break;
            };
            if bounds.intersects(&viewport) {
                first_visible.get_or_insert(i);
                last_visible = Some(i);
            }
            if bounds.intersects(&extended) {
                last_in_extended = Some(i);
            } else if last_visible.is_some() {
                break;
            }
            i += 1;
        }
        let first = first_visible.unwrap_or(top_ix);
        let last = last_visible.unwrap_or(first);
        let lower_measured = last_in_extended.unwrap_or(last).saturating_sub(last);
        let margin =
            lower_measured.clamp(OUTPUT_OVERDRAW_ROW_MARGIN, MAX_OUTPUT_OVERDRAW_ROW_MARGIN);
        let start = first.saturating_sub(margin);
        let end = last.saturating_add(margin).min(last_idx);
        Some(start..=end)
    }

    fn cell_within_overdraw(&self, id: &str) -> bool {
        let viewport = self.scroll.viewport_bounds();
        if viewport.size.height <= px(0.) {
            return true;
        }
        let Some(&index) = self.positions.get(id) else {
            return false;
        };
        self.protected_overdraw_row_range()
            .is_some_and(|range| range.contains(&index))
    }

    fn complete_output(
        &mut self,
        owner: &OutputOwner,
        token: &Arc<()>,
        result: Result<Vec<PresentedOutput>>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        const MAX_CACHED_STREAM_BYTES: usize = 256 * 1024;
        const TRANSCRIPT_CAPPED_LINES: usize = 12;

        {
            let Some(entry) = self.outputs.get_mut(owner) else {
                return;
            };
            if entry
                .pending
                .as_ref()
                .is_none_or(|pending| !Arc::ptr_eq(pending, token))
            {
                return;
            }
            entry.pending = None;
        }
        if let Err(ref error) = result
            && let OutputOwner::Run { id } = owner
            && is_output_permanently_expired(error)
        {
            self.expired_run_outputs.insert(id.clone());
            let was_verifying = self.pending_reconnect_widget_owners.remove(owner)
                || self.unverified_widget_owners.remove(owner);
            self.unverified_output_retry_attempts.remove(owner);
            if was_verifying {
                self.prune_widget_owner_references(owner);
            }
            self.evict_cached_output(owner);
            if let Some(cell_id) = self.runs.get(id).and_then(|v| v.run.cell.clone()) {
                if let Some(fallback) = self.cell_fallback_range_for_run(&cell_id, id) {
                    self.hydrate_output(&fallback, window, cx);
                }
                self.keep_position(&cell_id);
                self.remeasure(&cell_id);
            }
            self.remeasure_activity(id);
            cx.notify();
            return;
        }
        let interactive_gen = self.output_owner_interactive_generation(owner);
        let Some(entry) = self.outputs.get_mut(owner) else {
            return;
        };
        let before_items = entry.values.len();
        let was_loading = entry.error.is_none() && entry.received == 0;
        let had_error = entry.error.is_some();
        let prev_lines = self.stream_lines.get(owner).copied().unwrap_or(0);
        let mut all_stream = false;
        let mut gained_stream_text = false;
        let mut recorded_widgets = Vec::new();
        match result {
            Ok(mut outputs) => {
                if interactive_gen.is_none() {
                    for output in &mut outputs {
                        if let PresentedOutput::Widget(spec) = output {
                            *output = match spec.as_ref() {
                                crate::widgets::WidgetSpec::Markdown { text } => {
                                    PresentedOutput::Markdown(text.clone().into())
                                }
                                other => PresentedOutput::Text(other.plain_summary().into()),
                            };
                        }
                    }
                } else if let Some(producing_gen) = interactive_gen {
                    entry.kernel_generation = producing_gen;
                }
                all_stream = !outputs.is_empty()
                    && outputs
                        .iter()
                        .all(|out| matches!(out, PresentedOutput::Stream(..)));
                for out in &outputs {
                    if let PresentedOutput::Stream(_, text) = out {
                        let line_entry = self.stream_lines.entry(owner.clone()).or_insert(0);
                        let newlines = text.bytes().filter(|&b| b == b'\n').count();
                        if *line_entry == 0 && !text.is_empty() {
                            *line_entry = 1 + newlines;
                        } else {
                            *line_entry = line_entry.saturating_add(newlines);
                        }
                        let cache = self.stream_text.entry(owner.clone()).or_default();
                        if cache.len() < MAX_CACHED_STREAM_BYTES {
                            let was_empty = cache.is_empty();
                            let plain = crate::output::strip_ansi(text);
                            let remaining = MAX_CACHED_STREAM_BYTES.saturating_sub(cache.len());
                            if plain.len() <= remaining {
                                cache.push_str(&plain);
                            } else {
                                let cut = plain.floor_char_boundary(remaining);
                                cache.push_str(&plain[..cut]);
                            }
                            gained_stream_text |= was_empty && !cache.is_empty();
                        }
                    }
                }
                let before_bytes = entry.estimated_bytes;
                entry.append(outputs, owner, cx);
                let added_bytes = entry.estimated_bytes.saturating_sub(before_bytes);
                self.cached_output_bytes = self.cached_output_bytes.saturating_add(added_bytes);
                recorded_widgets = entry.widget_ids.clone();
                entry.error = None;
            }
            Err(error) => {
                entry.error = Some(explain(NotebookAction::ReadOutput, &error));
            }
        }
        let had_fetch_error = entry.error.is_some();
        let fully_loaded_owner_ok = !had_fetch_error
            && match owner {
                OutputOwner::Cell { id, .. } => self
                    .cell_outputs
                    .get(id)
                    .is_some_and(|range| range.owner == *owner && entry.received >= range.count),
                OutputOwner::Run { id } => self.runs.get(id).is_some_and(|view| {
                    view.outputs.owner == *owner && entry.received >= view.outputs.count
                }),
            };
        let stream_only_in_place = all_stream
            && !was_loading
            && !had_error
            && !gained_stream_text
            && !had_fetch_error
            && entry.values.len() == before_items;
        let recorded_set: HashSet<&str> = recorded_widgets.iter().map(String::as_str).collect();
        if fully_loaded_owner_ok {
            let mut pruned_widgets = Vec::new();
            self.widget_owners.retain(|widget_id, owners| {
                if !recorded_set.contains(widget_id.as_str()) {
                    owners.remove(owner);
                }
                if owners.is_empty() {
                    pruned_widgets.push(widget_id.clone());
                    false
                } else {
                    true
                }
            });
            for widget_id in pruned_widgets {
                self.widgets.prune_id(&widget_id);
            }
        }
        if let Some(producing_gen) = interactive_gen {
            for widget_id in recorded_widgets {
                self.widget_owners
                    .entry(widget_id.clone())
                    .or_default()
                    .insert(owner.clone());
                self.widgets
                    .bind_widget_generation(&widget_id, producing_gen);
            }
        }
        let was_awaiting_verification = self.pending_reconnect_widget_owners.contains(owner)
            || self.unverified_widget_owners.contains(owner);
        if was_awaiting_verification {
            if fully_loaded_owner_ok {
                self.pending_reconnect_widget_owners.remove(owner);
                self.unverified_widget_owners.remove(owner);
                self.unverified_output_retry_attempts.remove(owner);
                self.pending_reconnect_widget_flush = true;
                self.try_flush_verified_reconnect_widgets(window, cx);
            } else if had_fetch_error {
                // Keep failed output reads in `unverified_widget_owners` so pending widget updates
                // for this owner stay blocked (even when other owners finish!) until a subsequent
                // read succeeds and confirms the widget still exists.
                self.pending_reconnect_widget_owners.remove(owner);
                self.unverified_widget_owners.insert(owner.clone());
                if let Some(err_msg) = self.outputs.get(owner).and_then(|e| e.error.clone()) {
                    self.message = Some(err_msg);
                }
                self.schedule_unverified_output_retry(owner.clone(), window, cx);
                self.try_flush_verified_reconnect_widgets(window, cx);
            }
        }
        let preview_changed = self.finish_output_preview(owner, window, cx);
        self.touch_output_lru(owner);
        self.prune_output_cache(window);
        if !self.outputs.contains_key(owner) {
            if preview_changed {
                cx.notify();
            }
            return;
        }
        // When streaming appends to an already-capped TranscriptPane, Transcript::extend
        // already notified that standalone TranscriptPane entity; skip Notebook-level
        // remeasure/notify so active editors and unrelated cells never redraw during bursts.
        if stream_only_in_place && prev_lines >= TRANSCRIPT_CAPPED_LINES {
            if let OutputOwner::Run { id } = owner {
                self.hydrate_visible_stream(id, window, cx);
            }
            if preview_changed {
                cx.notify();
            }
            return;
        }
        match owner {
            OutputOwner::Cell { id, .. } => {
                self.keep_position(id);
                self.remeasure(id);
                if let Some(run_id) = self.shell.selected_run.clone()
                    && self.is_run_output_expired(&run_id)
                    && self.runs.get(&run_id).and_then(|v| v.run.cell.as_deref())
                        == Some(id.as_str())
                {
                    self.remeasure_activity(&run_id);
                }
            }
            OutputOwner::Run { id } => {
                self.hydrate_visible_stream(id, window, cx);
                if let Some(cell) = self.runs.get(id).and_then(|view| view.run.cell.clone()) {
                    self.keep_position(&cell);
                    self.remeasure(&cell);
                }
                self.remeasure_activity(id);
            }
        }
        cx.notify();
    }

    fn output_range_for_owner(&self, owner: &OutputOwner) -> Option<OutputRange> {
        match owner {
            OutputOwner::Cell { id, .. } => self
                .cell_outputs
                .get(id)
                .filter(|range| range.owner == *owner && range.count > 0)
                .cloned(),
            OutputOwner::Run { id } => self
                .runs
                .get(id)
                .map(|view| &view.outputs)
                .filter(|range| range.owner == *owner && range.count > 0)
                .cloned(),
        }
    }

    pub(crate) fn retry_failed_output(
        &mut self,
        range: OutputRange,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if let OutputOwner::Run { id } = &range.owner
            && self.expired_run_outputs.contains(id)
        {
            return;
        }
        #[cfg(test)]
        self.test_retried_output_owners.push(range.owner.clone());
        self.unverified_output_retry_attempts.remove(&range.owner);
        if let Some(entry) = self.outputs.get_mut(&range.owner) {
            if entry.pending.is_some() {
                return;
            }
            entry.requested = entry.received;
            entry.error = None;
        }
        self.hydrate_output(&range, window, cx);
        cx.notify();
    }

    fn rehydrate_unverified_widget_owners(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.connection.is_none() || self.unverified_widget_owners.is_empty() {
            return;
        }
        let owners: Vec<OutputOwner> = self.unverified_widget_owners.iter().cloned().collect();
        for owner in owners {
            if let Some(range) = self.output_range_for_owner(&owner) {
                if let Some(entry) = self.outputs.get_mut(&owner) {
                    if entry.pending.is_some() {
                        continue;
                    }
                    entry.requested = entry.received;
                    entry.error = None;
                }
                self.hydrate_output(&range, window, cx);
            }
        }
    }

    fn schedule_unverified_output_retry(
        &mut self,
        owner: OutputOwner,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        const MAX_UNVERIFIED_OUTPUT_AUTO_RETRIES: u8 = 2;
        if self.connection.is_none() {
            return;
        }
        let attempts = self
            .unverified_output_retry_attempts
            .entry(owner.clone())
            .or_insert(0);
        if *attempts >= MAX_UNVERIFIED_OUTPUT_AUTO_RETRIES {
            return;
        }
        *attempts += 1;
        let delay = Duration::from_millis(250 * u64::from(1u8 << attempts.saturating_sub(1)));
        let generation = self.generation;
        let timer = cx.background_executor().timer(delay);
        cx.spawn_in(window, async move |weak, cx| {
            timer.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                if this.generation != generation
                    || this.connection.is_none()
                    || !this.unverified_widget_owners.contains(&owner)
                {
                    return;
                }
                if let Some(range) = this.output_range_for_owner(&owner) {
                    if let Some(entry) = this.outputs.get_mut(&owner) {
                        if entry.pending.is_some() {
                            return;
                        }
                        entry.requested = entry.received;
                    }
                    this.hydrate_output(&range, window, cx);
                }
            });
        })
        .detach();
    }

    fn remote(
        &mut self,
        work: impl FnOnce(Client) -> Result<Reply> + Send + 'static,
        complete: impl FnOnce(&mut Self, Result<Reply>, &mut Window, &mut Context<Self>) + 'static,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.request_remote(
            work,
            move |this, result, window, cx| {
                complete(this, result, window, cx);
                cx.notify();
            },
            window,
            cx,
        );
    }

    pub(crate) fn request_remote(
        &mut self,
        work: impl FnOnce(Client) -> Result<Reply> + Send + 'static,
        complete: impl FnOnce(&mut Self, Result<Reply>, &mut Window, &mut Context<Self>) + 'static,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(connection) = &self.connection else {
            self.message = Some("Reconnect to the notebook to continue.".into());
            cx.notify();
            return;
        };
        let client = connection.client();
        let generation = self.generation;
        let task = cx.background_spawn(async move { work(client) });
        cx.spawn_in(window, async move |weak, cx| {
            let result = task.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                if this.generation == generation {
                    complete(this, result, window, cx);
                }
            });
        })
        .detach();
    }

    pub(crate) fn keep_run_as_cell(
        &mut self,
        id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.block_if_destructive_drive_pull_active("keeping a run as a cell", cx) {
            return;
        }
        self.command(Request::Keep { id }, window, cx);
    }

    pub fn command(&mut self, command: Request, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(command, Request::Keep { .. })
            && self.block_if_destructive_drive_pull_active("keeping a run as a cell", cx)
        {
            return;
        }
        #[cfg(test)]
        if self.connection.is_none() && self.test_connected_override {
            self.test_commands.push(command);
            cx.notify();
            return;
        }
        let action = NotebookAction::for_request(&command);
        self.remote(
            move |client| request(&client, command),
            move |this, result, _, _| {
                if let Ok(Reply::Runs(runs)) = &result {
                    for cell in runs.iter().filter_map(|r| r.cell.as_deref()) {
                        this.track_result(cell, Destination::Next);
                    }
                }
                this.message = result.err().map(|error| explain(action, &error));
            },
            window,
            cx,
        );
    }

    pub fn connected(&self) -> bool {
        #[cfg(test)]
        {
            self.connection.is_some() || self.test_connected_override
        }
        #[cfg(not(test))]
        {
            self.connection.is_some()
        }
    }

    pub(crate) fn connection_client(&self) -> Option<Client> {
        self.connection.as_ref().map(Connection::client)
    }

    pub(crate) fn connection_session_id(&self) -> Option<&str> {
        self.connection.as_ref().map(Connection::session_id)
    }

    pub(crate) fn bump_field_edit_generation(&mut self, id: &str) {
        if let Some(field) = self.fields.get_mut(id) {
            field.edit_generation = field.edit_generation.wrapping_add(1);
        }
    }

    pub(crate) fn note_draft_public(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.note_draft(window, cx)
    }

    pub(crate) fn positions_index_after_active(&self) -> Option<usize> {
        self.positions
            .get(&self.active)
            .map(|row| (row + 1).min(self.cell_count()))
    }

    pub(crate) fn publish_and_run(
        &mut self,
        run: bool,
        finish: Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if run {
            self.publish(true, finish, window, cx);
        } else {
            self.publish_all_unpublished(finish, window, cx);
        }
    }

    pub(crate) fn submit_sql_add(
        &mut self,
        submission: CellSubmission,
        connection: Option<String>,
        into: Option<String>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.submit_cell(
            submission,
            Box::new(move |this, accepted, window, cx| {
                if connection.is_some() || into.is_some() {
                    this.set_sql_meta(accepted.id.clone(), connection, into, window, cx);
                }
                this.enter_now(&accepted.id, true, true, window, cx);
            }),
            window,
            cx,
        );
    }

    pub(crate) fn ensure_stdin_input(
        &mut self,
        run: &str,
        sequence: u64,
        prompt: &str,
        password: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some((existing_run, existing_seq, entity)) = &self.stdin_input
            && existing_run == run
            && *existing_seq == sequence
        {
            return entity.clone();
        }
        let placeholder = if prompt.trim().is_empty() {
            if password {
                "Enter password…".to_owned()
            } else {
                "Enter input…".to_owned()
            }
        } else {
            prompt.trim().to_owned()
        };
        let entity = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(password)
                .placeholder(placeholder)
        });
        let run_id = run.to_owned();
        cx.subscribe_in(
            &entity,
            window,
            move |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_stdin_reply(run_id.clone(), sequence, window, cx);
                }
            },
        )
        .detach();
        entity.read(cx).focus_handle(cx).focus(window, cx);
        self.stdin_input = Some((run.to_owned(), sequence, entity.clone()));
        entity
    }

    pub(crate) fn submit_stdin_reply(
        &mut self,
        run: String,
        sequence: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((id, seq, input)) = self.stdin_input.take() else {
            cx.notify();
            return;
        };
        if id != run || seq != sequence {
            self.stdin_input = Some((id, seq, input));
            cx.notify();
            return;
        }
        let active_mismatch = self
            .state
            .as_ref()
            .and_then(|s| s.stdin_prompt.as_ref())
            .is_some_and(|p| p.run != run || p.sequence != sequence);
        if active_mismatch {
            cx.notify();
            return;
        }
        let text = input.read(cx).value().to_string();
        if self.connected() {
            self.command(
                Request::StdinReply {
                    run,
                    text,
                    sequence: (sequence > 0).then_some(sequence),
                },
                window,
                cx,
            );
        } else {
            cx.notify();
        }
    }

    pub(crate) fn start_edit_sql_into(
        &mut self,
        id: &str,
        current: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.block_if_destructive_drive_pull_active("updating SQL cell settings", cx) {
            return;
        }
        let initial_value = current
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let initial_text = initial_value.clone().unwrap_or_default();
        let captured_revision = self.cell(id).map(|cell| cell.revision);
        let entity = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(initial_text)
                .placeholder("var")
        });
        let cell_id = id.to_owned();
        cx.subscribe_in(
            &entity,
            window,
            move |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } | InputEvent::Blur => {
                    this.commit_sql_into(&cell_id, window, cx);
                }
                _ => {}
            },
        )
        .detach();
        entity.read(cx).focus_handle(cx).focus(window, cx);
        self.sql_into_edit = Some(SqlIntoEdit {
            cell_id: id.to_owned(),
            input: entity,
            initial_value,
            captured_revision,
        });
        cx.notify();
    }

    pub(crate) fn plan_commit_sql_into(&mut self, id: &str, cx: &App) -> Option<Request> {
        if self.pending_destructive_pull.is_some() {
            return None;
        }
        let edit = self.sql_into_edit.take()?;
        if edit.cell_id != id {
            self.sql_into_edit = Some(edit);
            return None;
        }
        let raw = edit.input.read(cx).value().trim().to_owned();
        let next_into = (!raw.is_empty()).then_some(raw);
        if next_into == edit.initial_value {
            return None;
        }
        let connection = self.cell(id).and_then(|c| c.sql_connection.clone());
        let expected_revision = edit
            .captured_revision
            .or_else(|| self.cell(id).map(|cell| cell.revision));
        Some(Request::SetSqlMeta {
            id: id.to_owned(),
            connection,
            into: next_into,
            expected_revision,
        })
    }

    pub(crate) fn commit_sql_into(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .sql_into_edit
            .as_ref()
            .is_none_or(|edit| edit.cell_id != id)
        {
            return;
        }
        if self.block_if_destructive_drive_pull_active("updating SQL cell settings", cx) {
            return;
        }
        if let Some(Request::SetSqlMeta {
            id,
            connection,
            into,
            expected_revision,
        }) = self.plan_commit_sql_into(id, cx)
        {
            self.set_sql_meta_with_revision(id, connection, into, expected_revision, window, cx);
        }
        cx.notify();
    }

    pub(crate) fn cancel_sql_into(&mut self, cx: &mut Context<Self>) {
        if self.sql_into_edit.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn has_cell_output_text(&self, range: &OutputRange) -> bool {
        self.stream_text
            .get(&range.owner)
            .is_some_and(|stream| !stream.is_empty())
            || self
                .outputs
                .get(&range.owner)
                .is_some_and(|entry| entry.has_copyable_result)
    }

    pub(crate) fn copy_cell_output_text(&self, range: &OutputRange) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(stream) = self.stream_text.get(&range.owner)
            && !stream.is_empty()
        {
            parts.push(stream.clone());
        }
        if let Some(entry) = self.outputs.get(&range.owner) {
            for item in &entry.values {
                if let OutputItem::Result(presented) = item
                    && let Some(text) = presented.copyable_text()
                    && !text.is_empty()
                {
                    parts.push(text);
                }
            }
        }
        (!parts.is_empty()).then(|| parts.join("\n"))
    }

    pub(crate) fn save_bytes_dialog(
        &mut self,
        suggested_name: String,
        bytes: Vec<u8>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let directory = self
            .path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .or_else(std::env::home_dir)
            .unwrap_or_else(|| PathBuf::from("."));
        let answer = cx.prompt_for_new_path(&directory, Some(&suggested_name));
        cx.spawn_in(window, async move |weak, cx| {
            let Ok(answer) = answer.await else { return };
            let dest = match answer {
                Ok(Some(path)) => path,
                Ok(None) => return,
                Err(error) => {
                    let _ = weak.update_in(cx, |this, _, cx| {
                        this.message = Some(explain(NotebookAction::ChooseFile, &error));
                        cx.notify();
                    });
                    return;
                }
            };
            let dest_write = dest.clone();
            let result = cx
                .background_spawn(async move { turbobook::write_atomic(&dest_write, &bytes) })
                .await;
            let _ = weak.update_in(cx, |this, window, cx| match result {
                Ok(()) => {
                    let name = dest
                        .file_name()
                        .unwrap_or(dest.as_os_str())
                        .to_string_lossy();
                    this.show_timed_notice(format!("Saved {name}"), window, cx);
                    cx.notify();
                }
                Err(error) => {
                    this.message = Some(format!("Save failed: {error:#}"));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn actor(&self) -> &str {
        self.connection.as_ref().map_or("", Connection::actor)
    }

    pub fn has_draft(&self) -> bool {
        self.pending_draft.is_some()
            || !self.unpublished_fields.is_empty()
            || !self.pending_replacements.is_empty()
    }

    fn has_dirty_live_fields(&self, cx: &App) -> bool {
        self.has_draft()
            || self.fields.iter().any(|(id, field)| {
                let live_text = field.input.read(cx).value();
                let matches_published = match self.cell(id) {
                    Some(cell) => live_text.as_ref() == cell.source.as_str(),
                    None if id.is_empty() => live_text.is_empty(),
                    None => self.state.is_none(),
                };
                field.dirty(id, cx) || field.conflict.is_some() || !matches_published
            })
    }

    fn has_live_uncommitted_editor_edits(&self, window: &mut Window, cx: &mut App) -> bool {
        if self.has_dirty_live_fields(cx) {
            return true;
        }
        let inputs: Vec<Entity<EditorState>> = self
            .fields
            .values()
            .map(|field| field.input.clone())
            .collect();
        inputs.iter().any(|input| composing(input, window, cx))
    }

    pub(super) fn has_active_draft(&self) -> bool {
        self.pending_draft.is_some()
    }

    pub(crate) fn has_cell_draft(&self, id: &str) -> bool {
        self.unpublished_fields.contains(id)
            || (self.active == id && self.pending_draft.is_some())
            || self.pending_replacements.iter().any(|r| r.id == id)
    }

    pub(crate) fn has_unsaved_agent_work(&self, cx: &App) -> bool {
        self.needs_agent_close_confirmation(cx)
    }

    fn sync_field_dirty_flag(&mut self, id: &str, cx: &App) -> bool {
        let dirty = self.fields.get(id).is_some_and(|field| field.dirty(id, cx));
        let changed = if dirty {
            self.unpublished_fields.insert(id.to_owned())
        } else {
            self.unpublished_fields.remove(id)
        };
        if changed {
            self.local_draft_generation = self.local_draft_generation.wrapping_add(1);
        }
        dirty
    }

    pub fn source_readonly(&self, id: &str) -> bool {
        self.close_editor_in_flight || self.inherited_cell(id) || !self.can_select_cell(id)
    }

    fn can_select_cell(&self, id: &str) -> bool {
        self.connected() || !self.has_draft() || self.active == id
    }

    pub fn saved_notice(&self) -> Option<&str> {
        self.saved_notice.as_ref().map(|(text, _)| text.as_str())
    }

    pub fn dismiss_notice(&mut self, cx: &mut Context<Self>) {
        self.message = None;
        self.saved_notice = None;
        cx.notify();
    }

    // GPUI looks for offscreen keyboard focus among all registered rows.
    // Only the current editor needs to stay mounted outside the viewport.
    fn pin_active_editor(&mut self) {
        let active = self
            .fields
            .get(&self.active)
            .filter(|field| field.editor.is_some());
        let next = active.map(|_| self.active.as_str());
        if self.pinned_editor.as_deref() == next {
            return;
        }
        let anchor = self.scroll.logical_scroll_top();
        if let Some(id) = self.pinned_editor.take()
            && let Some(&index) = self.positions.get(&id)
        {
            self.scroll.splice(index..index + 1, 1);
        }
        if let Some(field) = active
            && let Some(&index) = self.positions.get(&self.active)
        {
            self.scroll
                .splice_focusable(index..index + 1, [Some(field.focus.clone())]);
            self.pinned_editor = Some(self.active.clone());
        }
        if self.scroll.logical_scroll_top() != anchor {
            self.scroll.scroll_to(anchor);
        }
    }

    pub fn active_editor(&self) -> Option<&Editor> {
        self.fields.get(&self.active)?.editor.as_deref()
    }

    pub fn active_mode(&self) -> Mode {
        self.active_editor().map_or(Mode::Normal, Editor::mode)
    }

    pub fn active_prompt(&self) -> Option<(&str, String)> {
        self.active_editor().and_then(Editor::prompt)
    }

    pub fn is_markdown_editing(&self, id: &str) -> bool {
        self.editing_markdown.as_deref() == Some(id)
    }

    fn finish_wrap_check(&mut self, key: &str, cx: &mut Context<Self>) {
        let Some(field) = self.fields.get_mut(key) else {
            return;
        };
        field.wrap_check_pending = false;
        let visual = visual_line_count(field.input.read(cx));
        if visual != field.lines {
            field.lines = visual;
            self.remeasure(key);
            cx.notify();
        }
    }

    fn schedule_post_layout_wrap_check(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(field) = self.fields.get_mut(id) else {
            return;
        };
        if field.wrap_check_pending {
            return;
        }
        field.wrap_check_pending = true;
        let key = id.to_owned();
        let weak = cx.weak_entity();
        cx.defer(move |cx| {
            let _ = weak.update(cx, |this, cx| this.finish_wrap_check(&key, cx));
        });
    }

    fn schedule_next_frame_wrap_check(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(field) = self.fields.get_mut(id) else {
            return;
        };
        if field.wrap_check_pending {
            return;
        }
        field.wrap_check_pending = true;
        let key = id.to_owned();
        let weak = cx.weak_entity();
        window.on_next_frame(move |_, cx| {
            let _ = weak.update(cx, |this, cx| this.finish_wrap_check(&key, cx));
        });
    }

    pub fn sync_visual_lines(
        &mut self,
        id: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let Some(field) = self.fields.get_mut(id) else {
            return 1;
        };
        let visual = visual_line_count(field.input.read(cx));
        if visual != field.lines {
            field.lines = visual;
            field.needs_wrap_check = false;
            let key = id.to_owned();
            let weak = cx.weak_entity();
            cx.defer(move |cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.remeasure(&key);
                    cx.notify();
                });
            });
        } else if field.needs_wrap_check {
            field.needs_wrap_check = false;
            self.schedule_post_layout_wrap_check(id, cx);
        }
        visual
    }

    pub fn check_layout_metrics(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use gpui_kit::component::ActiveTheme as _;

        let current_font = cx.theme().mono_font_size;
        let mut current_width = window.viewport_size().width;
        if self.project_picker_open() && crate::appearance::Shell::navigator_pinned(window) {
            current_width -= self.shell.effective_left_width();
        }
        if self.shell.pane_open && crate::appearance::Shell::pane_pinned(window) {
            current_width -= self.shell.effective_right_width(window);
        }
        let font_changed = self.font_size != current_font;
        let width_changed = self.viewport_width != current_width;
        if !font_changed && !width_changed {
            return;
        }
        self.font_size = current_font;
        self.viewport_width = current_width;
        for field in self.fields.values_mut() {
            field.needs_wrap_check = true;
            if font_changed {
                field.lines = visual_line_count(field.input.read(cx));
            }
        }
        if font_changed && !self.rows.is_empty() {
            self.scroll.remeasure_items(0..self.rows.len());
        }
        if width_changed && self.rows.len() > PREVIEW_FIELDS {
            self.estimate_heights = true;
        }
    }

    pub(crate) fn prepare_scroll(&mut self, cx: &mut Context<Self>) {
        self.pin_active_editor();
        if !std::mem::take(&mut self.estimate_heights) {
            return;
        }
        // List drops height hints when it first sees a new width. Seed only
        // the missing heights after layout so a long file has a usable thumb.
        let weak = cx.weak_entity();
        cx.defer(move |cx| {
            let _ = weak.update(cx, |book, cx| {
                book.scroll.clone().with_uniform_item_height(px(160.));
                cx.notify();
            });
        });
    }

    fn create_field(
        &mut self,
        id: String,
        kind: CellKind,
        source: String,
        revision: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let language = cell_language(kind);
        let placeholder = cell_placeholder(kind);
        let input = cx.new(|cx| {
            EditorState::new(window, cx)
                .soft_wrap(true)
                .clip_layout_to_parent()
                // Cells expand to fit. Extra scroll rows would trap wheel
                // events over source instead of scrolling the notebook.
                .scroll_beyond_last_line(Some(0))
                .language(language)
                .default_value(source.clone())
                .placeholder(placeholder)
        });
        let key = id.clone();
        let subscription =
            cx.subscribe_in(&input, window, move |this, input, event, window, cx| {
                if matches!(event, InputEvent::Change) {
                    #[cfg(target_os = "macos")]
                    if this.active == key && input.read(cx).focus_handle(cx).is_focused(window) {
                        this.input_presentation.request(window);
                    }
                    let lines = visual_line_count(input.read(cx));
                    let is_programmatic = {
                        let Some(field) = this.fields.get_mut(&key) else {
                            return;
                        };
                        if field.programmatic_replace_pending > 0 {
                            field.programmatic_replace_pending -= 1;
                            let matches_expected = field
                                .programmatic_replace_text
                                .as_deref()
                                .is_some_and(|expected| input.read(cx).text() == expected);
                            if field.programmatic_replace_pending == 0 {
                                field.programmatic_replace_text = None;
                            }
                            matches_expected
                        } else {
                            false
                        }
                    };
                    let Some(field) = this.fields.get_mut(&key) else {
                        return;
                    };
                    if !is_programmatic {
                        field.edit_generation = field.edit_generation.wrapping_add(1);
                    }
                    let height_changed = std::mem::replace(&mut field.lines, lines) != lines;
                    if height_changed {
                        this.remeasure(&key);
                    }
                    this.schedule_next_frame_wrap_check(&key, window, cx);
                    let hover_cleared = this.lsp.hover.take().is_some();
                    let popover_cleared = this.lsp.popover.take().is_some();
                    this.schedule_lsp_sync(window, cx);
                    let draft_display_changed = if is_programmatic {
                        if this.active == key {
                            this.note_draft_sync(window, cx)
                        } else {
                            let was_unsaved = this.has_draft();
                            let _ = this.sync_field_dirty_flag(&key, cx);
                            this.has_draft() != was_unsaved
                        }
                    } else if this.active == key {
                        this.note_draft(window, cx)
                    } else {
                        let was_unsaved = this.has_draft();
                        let _ = this.sync_field_dirty_flag(&key, cx);
                        this.local_draft_generation = this.local_draft_generation.wrapping_add(1);
                        if this.close_after_draft
                            || this.pending_close
                            || this.active_close_attempt.is_some()
                        {
                            this.cancel_pending_close_deferred(cx);
                        }
                        this.has_draft() != was_unsaved
                    };
                    if height_changed || draft_display_changed || hover_cleared || popover_cleared {
                        cx.notify();
                    }
                } else if matches!(event, InputEvent::Focus) && this.active != key {
                    this.enter(&key, false, window, cx);
                } else if matches!(event, InputEvent::Blur)
                    && this.editing_markdown.as_deref() == Some(key.as_str())
                {
                    let key = key.clone();
                    let input = input.clone();
                    let weak = cx.weak_entity();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            if this.editing_markdown.as_deref() == Some(key.as_str())
                                && !this.publishing
                                && !input.read(cx).focus_handle(cx).is_focused(window)
                            {
                                this.finish_markdown_edit(&key, false, false, window, cx);
                            }
                        });
                    });
                }
            });
        let lines = visual_line_count(input.read(cx));
        let editor = id.is_empty().then(|| Box::new(Editor::new(&source, true)));
        self.fields.insert(
            id,
            Field {
                input,
                focus: cx.focus_handle(),
                painted_cursor: std::cell::Cell::new(None),
                kind,
                editor,
                lines,
                needs_wrap_check: true,
                wrap_check_pending: false,
                base: source.into(),
                revision,
                edit_generation: 0,
                programmatic_replace_pending: 0,
                programmatic_replace_text: None,
                conflict: None,
                _subscription: subscription,
            },
        );
    }

    pub(crate) fn render_field(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_field(id, window, cx);
        if id.is_empty() || self.fields[id].editor.is_some() {
            return;
        }
        // Keep the working set of unedited native editors bounded. Moving
        // back into a row refreshes its position without recreating it.
        if let Some(i) = self.preview_fields.iter().rposition(|key| key == id) {
            let key = self.preview_fields.remove(i).unwrap();
            self.preview_fields.push_back(key);
            return;
        }
        self.preview_fields.push_back(id.to_owned());
        if self.preview_fields.len() > PREVIEW_FIELDS
            && let Some(old) = self.preview_fields.pop_front()
            && old != self.active
            && self.fields.get(&old).is_some_and(|f| {
                f.editor.is_none()
                    && f.conflict.is_none()
                    && !f.input.read(cx).focus_handle(cx).is_focused(window)
                    && !f.dirty(&old, cx)
                    && !composing(&f.input, window, cx)
            })
        {
            self.fields.remove(&old);
        }
    }

    pub fn ensure_field(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.fields.contains_key(id) {
            return;
        }
        if id.is_empty() {
            self.create_field(id.into(), CellKind::Code, String::new(), None, window, cx);
        } else if let Some(cell) = self.cell(id) {
            self.create_field(
                id.into(),
                cell.kind,
                cell.source.clone(),
                Some(cell.revision),
                window,
                cx,
            );
        }
    }

    pub fn cell(&self, id: &str) -> Option<&Cell> {
        self.positions
            .get(id)
            .and_then(|index| self.state.as_ref()?.cells.get(*index))
            .filter(|cell| cell.id == id)
    }

    fn set_state(&mut self, state: Snapshot, window: &mut Window, cx: &mut Context<Self>) {
        if self.branch_id().is_some() {
            self.path.clone_from(&state.path);
        } else if self.state.is_none() || self.path != state.path {
            self.path.clone_from(&state.path);
            let local_path = self.path.as_deref().filter(|_| self.remote.is_none());
            crate::notebook_path_changed(window.window_handle(), local_path, cx);
            set_document_title(local_path, window);
            if let Some(workspace) = self
                .workspace
                .as_ref()
                .and_then(gpui_kit::WeakEntity::upgrade)
            {
                let entity = cx.entity();
                let project = local_path.and_then(|p| {
                    crate::preferences::Preferences::current(cx)
                        .project_root(p, self.bound_project_root(cx).as_deref())
                        .ok()
                });
                window.defer(cx, move |window, cx| {
                    workspace.update(cx, |workspace, cx| {
                        workspace.sync_tab_project(&entity, project, window, cx);
                    });
                });
            }
        }
        self.state = Some(state);
    }

    pub(crate) fn receive(&mut self, state: Snapshot, window: &mut Window, cx: &mut Context<Self>) {
        let next_kernel_generation = snapshot_kernel_generation(&state);
        let next_drive_sync = DriveSyncServerState::from_snapshot(&state);
        self.receive_with_state_flags(state, next_kernel_generation, next_drive_sync, window, cx);
    }

    #[cfg(test)]
    pub(crate) fn receive_with_kernel_generation(
        &mut self,
        state: Snapshot,
        next_kernel_generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next_drive_sync = DriveSyncServerState::from_snapshot(&state);
        self.receive_with_state_flags(state, next_kernel_generation, next_drive_sync, window, cx);
    }

    pub(crate) fn receive_with_state_flags(
        &mut self,
        mut state: Snapshot,
        next_kernel_generation: u64,
        next_drive_sync: DriveSyncServerState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .state
            .as_ref()
            .is_some_and(|old| old.id == state.id && old.event > state.event)
        {
            return;
        }
        let switching_session = self.state.as_ref().is_some_and(|old| old.id != state.id);
        let first = self.state.is_none();
        if switching_session || first {
            self.last_kernel_generation_event = state.event;
            self.last_drive_sync_state_event = state.event;
        } else {
            self.last_kernel_generation_event = self.last_kernel_generation_event.max(state.event);
            self.last_drive_sync_state_event = self.last_drive_sync_state_event.max(state.event);
        }
        if switching_session {
            self.kernel_generation = Some(next_kernel_generation);
            self.reset_kernel_widgets();
            self.pending_local_drive_meta = None;
            self.last_observed_drive_pull_outcome = next_drive_sync.last_pull_outcome.clone();
        } else {
            self.sync_kernel_generation(next_kernel_generation);
            if let Some(outcome) = &next_drive_sync.last_pull_outcome {
                self.last_observed_drive_pull_outcome = Some(outcome.clone());
            }
        }
        self.server_drive_sync_in_flight = next_drive_sync.in_flight;
        self.reconcile_local_drive_meta(&mut state, None);
        let source_changed = self.state.as_ref().is_none_or(|old| {
            old.id != state.id
                || old.path != state.path
                || old.cells.len() != state.cells.len()
                || old.cells.iter().zip(&state.cells).any(|(prior, cell)| {
                    prior.id != cell.id
                        || prior.revision != cell.revision
                        || prior.source != cell.source
                        || prior.kind != cell.kind
                })
        });
        let existing: HashSet<_> = state.cells.iter().map(|cell| cell.id.as_str()).collect();
        let missing: Vec<_> = self
            .fields
            .keys()
            .filter(|id| !id.is_empty() && !existing.contains(id.as_str()))
            .cloned()
            .collect();
        for id in missing {
            self.retain_deleted_field(&id, window, cx);
        }
        self.collapsed_cells
            .retain(|id| existing.contains(id.as_str()));
        self.collapsed_outputs
            .retain(|id| existing.contains(id.as_str()));
        for cell in &state.cells {
            self.sync_field(cell, window, cx);
            self.sync_cell_collapse(cell);
        }
        if let Some(prompt) = &state.stdin_prompt {
            if self
                .stdin_input
                .as_ref()
                .is_some_and(|(run, seq, _)| *run != prompt.run || *seq != prompt.sequence)
            {
                self.stdin_input = None;
            }
        } else {
            self.stdin_input = None;
        }
        self.set_state(state, window, cx);
        self.reconcile_rows();
        if source_changed {
            self.lsp.note_document_changed();
            self.agent_sources_changed(cx);
        }
    }

    fn sync_field(&mut self, cell: &Cell, window: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = self.fields.get_mut(&cell.id) else {
            return;
        };
        if field.kind != cell.kind {
            field.kind = cell.kind;
            let language = cell_language(cell.kind);
            let placeholder = cell_placeholder(cell.kind);
            field.input.update(cx, |input, cx| {
                input.set_highlighter(language, cx);
                input.set_placeholder(placeholder, window, cx);
            });
            if cell.kind != CellKind::Markdown
                && self.editing_markdown.as_deref() == Some(cell.id.as_str())
            {
                self.editing_markdown = None;
            }
        }
        let field = self.fields.get_mut(&cell.id).expect("field exists");
        // If this field held a deleted-cell conflict (`revision == None`) and another editor
        // undid the deletion, reconcile the conflict against the restored cell's live revision
        // and source so "Keep my edits" updates the restored cell instead of adding a duplicate.
        if let Some(conflict) = field.conflict.as_mut()
            && conflict.revision.is_none()
        {
            conflict.published = Some(cell.source.clone());
            conflict.revision = Some(cell.revision);
            self.remeasure(&cell.id);
        }
        let field = self.fields.get_mut(&cell.id).expect("field exists");
        if (field.revision == Some(cell.revision) && field.base.as_ref() == cell.source.as_str())
            || field.dirty(&cell.id, cx)
            || field.editor.as_deref().and_then(Editor::prompt).is_some()
            || composing(&field.input, window, cx)
        {
            return;
        }
        field.base = Arc::from(cell.source.as_str());
        field.revision = Some(cell.revision);
        field.conflict = None;
        let offset = field.replace_source_programmatic(&cell.source, window, cx);
        field.lines = visual_line_count(field.input.read(cx));
        field.sync_editor(&cell.source, offset);
        self.lsp.note_document_changed();
        self.sync_field_dirty_flag(&cell.id, cx);
        self.remeasure(&cell.id);
    }

    /// Shared cleanup for a deleted cell across subscription delete, local delete
    /// reply success, and explicit discard — safe regardless of reply ordering.
    fn clear_deleted_cell_state(&mut self, id: &str) {
        self.fields.remove(id);
        let removed_unpublished = self.unpublished_fields.remove(id);
        let before_repl = self.pending_replacements.len();
        self.pending_replacements.retain(|entry| entry.id != id);
        let removed_repl = self.pending_replacements.len() != before_repl;
        let removed_pending =
            if self.pending_draft.as_ref().and_then(|d| d.cell.as_deref()) == Some(id) {
                self.pending_draft = None;
                true
            } else {
                false
            };
        if removed_unpublished || removed_repl || removed_pending {
            self.local_draft_generation = self.local_draft_generation.wrapping_add(1);
        }
        self.collapsed_cells.remove(id);
        self.collapsed_outputs.remove(id);
        self.colab_forms.clear_cell(id);
        if self.editing_markdown.as_deref() == Some(id) {
            self.editing_markdown = None;
        }
        if self
            .sql_into_edit
            .as_ref()
            .is_some_and(|edit| edit.cell_id == id)
        {
            self.sql_into_edit = None;
        }
    }

    fn retain_deleted_field(&mut self, id: &str, window: &mut Window, cx: &mut App) {
        let is_composing = self
            .fields
            .get(id)
            .map(|field| field.input.clone())
            .is_some_and(|input| composing(&input, window, cx));
        if self
            .fields
            .get(id)
            .is_some_and(|field| field.dirty(id, cx) || field.conflict.is_some() || is_composing)
        {
            self.unpublished_fields.insert(id.to_owned());
            if let Some(field) = self.fields.get_mut(id) {
                field.conflict = Some(Conflict {
                    published: None,
                    revision: None,
                });
            }
            return;
        }
        self.clear_deleted_cell_state(id);
        if self.active == id {
            self.active.clear();
        }
    }

    fn reconcile_rows(&mut self) {
        let Some(state) = &self.state else { return };
        let mut ids: Vec<String> = state.cells.iter().map(|cell| cell.id.clone()).collect();
        let live: HashSet<&str> = state.cells.iter().map(|cell| cell.id.as_str()).collect();
        let mut retained_deleted: Vec<String> = self
            .fields
            .iter()
            .filter(|(id, field)| {
                !id.is_empty()
                    && !live.contains(id.as_str())
                    && (**id == self.active
                        || self.unpublished_fields.contains(id.as_str())
                        || field.conflict.is_some())
            })
            .map(|(id, _)| id.clone())
            .collect();
        retained_deleted.sort_by(|a, b| {
            let pos_a = self.positions.get(a).copied().unwrap_or(usize::MAX);
            let pos_b = self.positions.get(b).copied().unwrap_or(usize::MAX);
            pos_a.cmp(&pos_b).then_with(|| a.cmp(b))
        });
        ids.extend(retained_deleted);
        ids.push(EMPTY_CELL.into());
        if ids == self.rows {
            return;
        }
        let top = self.scroll.logical_scroll_top();
        let anchor = self.rows.get(top.item_ix);
        let common_start = self
            .rows
            .iter()
            .zip(&ids)
            .take_while(|(old, new)| old == new)
            .count();
        let common_end = self.rows[common_start..]
            .iter()
            .rev()
            .zip(ids[common_start..].iter().rev())
            .take_while(|(old, new)| old == new)
            .count();
        self.positions = ids
            .iter()
            .enumerate()
            .map(|(index, id)| (id.clone(), index))
            .collect();
        let changed = common_start..self.rows.len() - common_end;
        let count = ids.len() - common_start - common_end;
        if self
            .pinned_editor
            .as_ref()
            .is_some_and(|id| self.rows[changed.clone()].contains(id))
        {
            self.pinned_editor = None;
        }
        self.estimate_heights |= count > PREVIEW_FIELDS;
        self.scroll.splice(changed, count);
        if let Some(index) = anchor.and_then(|id| self.positions.get(id)).copied() {
            self.scroll.scroll_to(ListOffset {
                item_ix: index,
                offset_in_item: top.offset_in_item,
            });
        }
        self.rows = ids;
    }

    pub(crate) fn remeasure(&self, id: &str) {
        if let Some(index) = self.positions.get(id).copied() {
            self.scroll.remeasure_items(index..index + 1);
        }
    }

    fn note_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.note_draft_inner(true, window, cx)
    }

    pub(crate) fn note_draft_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.note_draft_inner(false, window, cx)
    }

    fn note_draft_inner(
        &mut self,
        from_user_edit: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let was_unsaved = self.has_draft();
        let active_id = self.active.clone();
        self.sync_field_dirty_flag(&active_id, cx);
        let suppressed_for_pull =
            self.field_confirmed_for_destructive_pull_discard(&active_id, window, cx);
        let next = (!suppressed_for_pull)
            .then(|| self.fields.get(&self.active))
            .flatten()
            .and_then(|field| {
                let source = field.input.read(cx).text();
                field.dirty(&self.active, cx).then(|| LocalDraft {
                    cell: (!self.active.is_empty()).then(|| self.active.clone()),
                    base_revision: field.revision,
                    base: field.base.clone(),
                    source: source.clone(),
                })
            });
        if self.pending_draft != next {
            self.pending_draft = next;
            self.local_draft_generation = self.local_draft_generation.wrapping_add(1);
            // Only actual user edits cancel an active Save-and-Close attempt; publication
            // acknowledgements clearing cell 1 while cell 2 remains dirty must NOT cancel it.
            if from_user_edit
                && (self.close_after_draft
                    || self.pending_close
                    || self.active_close_attempt.is_some())
            {
                self.cancel_pending_close_deferred(cx);
            }
        }
        let changed = self.has_draft() != was_unsaved;
        self.schedule_draft(window, cx);
        if !changed {
            return false;
        }
        let cell_label_changed = self
            .cell(&self.active)
            .is_some_and(|cell| cell.result_revision.is_some() || cell.previous_session)
            || self
                .cell_outputs
                .get(&self.active)
                .is_some_and(|range| range.count != 0);
        if cell_label_changed {
            self.remeasure(&self.active);
        }
        cell_label_changed || !self.connected() || !self.state.as_ref().is_some_and(Snapshot::dirty)
    }

    fn draft_suppressed_by_destructive_pull(&self) -> bool {
        self.pending_destructive_pull.is_some()
    }

    fn schedule_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.draft_suppressed_by_destructive_pull()
            || self.pending_draft == self.draft_saved
            || self.sending_draft
            || !self.connected()
        {
            self.draft_timer.take();
            return;
        }
        self.start_draft_timer(window, cx, Self::send_draft);
    }

    fn start_draft_timer(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        flush: fn(&mut Self, &mut Window, &mut Context<Self>),
    ) {
        if self.draft_timer.is_some() {
            return;
        }
        let timer = cx.background_executor().timer(Duration::from_millis(160));
        self.draft_timer = Some(cx.spawn_in(window, async move |weak, cx| {
            timer.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                let _timer = this.draft_timer.take();
                flush(this, window, cx);
            });
        }));
    }

    fn send_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.draft_suppressed_by_destructive_pull() {
            return;
        }
        let sent = self.pending_draft.clone();
        self.sending_draft = true;
        #[cfg(test)]
        if self.connection.is_none() && self.test_connected_override {
            self.test_sent_drafts.push(sent.clone().map(Draft::from));
            self.finish_draft_reply(sent, Ok(Reply::Ok), window, cx);
            return;
        }
        let draft = sent.clone();
        self.request_remote(
            move |client| match request(
                &client,
                Request::Draft {
                    draft: draft.map(Draft::from),
                },
            )? {
                Reply::Ok => Ok(Reply::Ok),
                _ => bail!("The session did not confirm the draft."),
            },
            move |this, result, window, cx| {
                this.finish_draft_reply(sent, result, window, cx);
            },
            window,
            cx,
        );
    }

    fn finish_draft_reply(
        &mut self,
        sent: Option<LocalDraft>,
        result: Result<Reply>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sending_draft = false;
        match result {
            Ok(_) => {
                self.draft_saved = sent;
                let closed = self
                    .active_close_attempt
                    .is_some_and(|attempt_id| self.finish_close_after_save(attempt_id, window, cx));
                if !closed {
                    self.schedule_draft(window, cx);
                }
            }
            Err(error) => {
                let was_closing = std::mem::take(&mut self.close_after_draft);
                if was_closing || self.pending_close || self.active_close_attempt.is_some() {
                    self.cancel_pending_close(window, cx);
                }
                self.message = Some(explain(NotebookAction::StoreDraft, &error));
                cx.notify();
            }
        }
    }

    fn maybe_recover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.state.as_ref().filter(|state| state.recovery_available) else {
            return;
        };
        let detail = recovery_detail(state.unknown_runs.len());
        let answer = window.prompt(
            PromptLevel::Warning,
            "Recover unsaved notebook edits?",
            Some(&detail),
            &["Recover", "Discard Recovery"],
            cx,
        );
        cx.spawn_in(window, async move |weak, cx| {
            let Ok(answer) = answer.await else { return };
            let _ = weak.update_in(cx, |this, window, cx| {
                this.recovering = answer == 0;
                this.remote(
                    move |client| {
                        request(
                            &client,
                            Request::Recover {
                                restore: answer == 0,
                            },
                        )
                    },
                    |this, result, _, _| {
                        if let Err(error) = result {
                            this.recovering = false;
                            this.message = Some(explain(NotebookAction::Recover, &error));
                        }
                    },
                    window,
                    cx,
                );
            });
        })
        .detach();
    }

    pub fn choose_recovered_draft(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = &self.state else { return };
        let count = state.recovered_drafts.len();
        if count == 0 {
            return;
        }
        let index = index % count;
        let draft = state.recovered_drafts[index].clone();
        let subject = match draft.cell.as_deref() {
            Some(id) if self.cell(id).is_some() => format!("Cell {}", self.row(id) + 1),
            Some(_) => "Deleted cell".into(),
            None => "New cell".into(),
        };
        let title = format!("Recovered edits {} of {count} · {subject}", index + 1);
        let preview: String = draft.source.chars().take(512).collect();
        let choices: &[&str] = if count > 1 {
            &["Open Edit", "Next Edit", "Cancel"]
        } else {
            &["Open Edit", "Cancel"]
        };
        let answer = window.prompt(PromptLevel::Info, &title, Some(&preview), choices, cx);
        cx.spawn_in(window, async move |weak, cx| {
            let Ok(answer) = answer.await else { return };
            let _ = weak.update_in(cx, |this, window, cx| match answer {
                0 => this.open_recovered_draft(draft, window, cx),
                1 if count > 1 => this.choose_recovered_draft(index + 1, window, cx),
                _ => {}
            });
        })
        .detach();
    }

    pub(crate) fn open_recovered_draft(
        &mut self,
        draft: Draft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.block_if_destructive_drive_pull_active("opening recovered edits", cx) {
            return;
        }
        if !self
            .state
            .as_ref()
            .is_some_and(|state| state.recovered_drafts.contains(&draft))
        {
            self.message = Some("Another window already opened these recovered edits.".into());
            cx.notify();
            return;
        }
        if self.has_draft()
            || self.publishing
            || self.sending_draft
            || self
                .fields
                .get(&self.active)
                .is_some_and(|field| composing(&field.input, window, cx))
        {
            self.message = Some("Finish the current edit before opening recovered edits.".into());
            cx.notify();
            return;
        }
        let id = draft.cell.unwrap_or_default();
        if !self.fields.contains_key(&id) {
            let kind = self.cell(&id).map_or(CellKind::Code, |cell| cell.kind);
            self.create_field(
                id.clone(),
                kind,
                draft.base.clone(),
                draft.base_revision,
                window,
                cx,
            );
        }
        let missing = !id.is_empty() && self.cell(&id).is_none();
        let field = self.fields.get_mut(&id).expect("recovered editor exists");
        field.base = draft.base.into();
        field.revision = draft.base_revision;
        field.conflict = missing.then_some(Conflict {
            published: None,
            revision: None,
        });
        let is_markdown = field.kind == CellKind::Markdown;
        let recovered_source = draft.source;
        field.input.update(cx, |input, cx| {
            input.set_value(recovered_source.clone(), window, cx);
        });
        field.edit_generation = field.edit_generation.wrapping_add(1);
        field.lines = visual_line_count(field.input.read(cx));
        let cursor = field.input.read(cx).cursor();
        field.sync_editor(&recovered_source, cursor);
        self.active.clone_from(&id);
        self.sync_field_dirty_flag(&id, cx);
        if is_markdown {
            self.editing_markdown = Some(id.clone());
        }
        self.reconcile_rows();
        self.remeasure(&id);
        self.lsp.clear_popups();
        self.lsp.invalidate_diagnostics();
        self.schedule_lsp_sync(window, cx);
        self.enter_now(&id, true, true, window, cx);
        // Claim exactly the selected recovery text before subsequent typing can change it.
        if self.connected() {
            self.draft_timer.take();
            self.send_draft(window, cx);
        }
    }

    pub fn refresh_discovered_pythons(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cwd = self
            .path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .or_else(|| {
                let dir = std::env::current_dir().ok()?;
                if dir == Path::new("/") {
                    std::env::var_os("HOME").map(PathBuf::from).or(Some(dir))
                } else {
                    Some(dir)
                }
            })
            .unwrap_or_else(|| PathBuf::from("."));
        let task = cx.background_spawn(async move { turbobook::client::discover_pythons(&cwd) });
        cx.spawn_in(window, async move |weak, cx| {
            let pythons = task.await;
            let _ = weak.update_in(cx, |this, _, cx| {
                this.discovered_pythons = pythons;
                cx.notify();
            });
        })
        .detach();
    }

    pub fn interpreter_help(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        drop(window.prompt(
            PromptLevel::Info,
            "Choose Python 3.12 or later",
            Some("Select the Python executable in your environment, such as .venv/bin/python in the notebook folder. To see the path in a terminal, run python3 -c 'import sys; print(sys.executable)'. Check the version with python3 --version."),
            &["OK"],
            cx,
        ));
    }

    pub fn pick_interpreter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(feature = "mac-app-store")]
        {
            let _ = window;
            self.message = Some(
                "Mac App Store builds run inside the sandbox with the bundled Python or Google Colab."
                    .into(),
            );
            cx.notify();
        }
        #[cfg(not(feature = "mac-app-store"))]
        {
            let result = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
                files: true,
                directories: false,
                multiple: false,
                prompt: Some("Choose Python 3.12 or later".into()),
            });
            cx.spawn_in(window, async move |weak, cx| {
                let Ok(result) = result.await else { return };
                let _ = weak.update_in(cx, |this, window, cx| match result {
                    Ok(Some(paths)) => {
                        if let Some(path) = paths.into_iter().next() {
                            this.connect(Some(path), window, cx);
                        }
                    }
                    Err(error) => {
                        this.message = Some(explain(NotebookAction::ChooseFile, &error));
                        cx.notify();
                    }
                    Ok(None) => {}
                });
            })
            .detach();
        }
    }

    fn publish(&mut self, run: bool, finish: Action, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.active.clone();
        self.publish_cell(id, run, finish, window, cx);
    }

    fn next_unpublished_cell(&self, window: &mut Window, cx: &mut App) -> Option<String> {
        let is_publishable = |id: &str, window: &mut Window, cx: &mut App| {
            if self.field_confirmed_for_destructive_pull_discard(id, window, cx) {
                return false;
            }
            let Some(field) = self.fields.get(id) else {
                return false;
            };
            if id.is_empty() {
                !field.input.read(cx).value().trim().is_empty()
            } else {
                field.dirty(id, cx)
            }
        };
        for id in &self.rows {
            if is_publishable(id, window, cx) {
                return Some(id.clone());
            }
        }
        let mut extras: Vec<String> = self.unpublished_fields.iter().cloned().collect();
        extras.sort();
        extras.into_iter().find(|id| is_publishable(id, window, cx))
    }

    fn publish_all_unpublished(
        &mut self,
        finish: Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pending_destructive_pull.is_some() {
            if self.pending_close {
                self.cancel_pending_close(window, cx);
            }
            self.controls.advance = 0;
            self.message = Some(
                "Wait for the Google Drive pull to finish before editing, running, or saving cells."
                    .into(),
            );
            cx.notify();
            return;
        }
        if self.publishing || !self.pending_replacements.is_empty() {
            if self.pending_close {
                self.cancel_pending_close(window, cx);
            }
            return;
        }
        if let Some(id) = self.next_unpublished_cell(window, cx) {
            self.publish_cell(
                id,
                false,
                Box::new(move |this, window, cx| {
                    this.publish_all_unpublished(finish, window, cx);
                }),
                window,
                cx,
            );
            return;
        }
        finish(self, window, cx);
    }

    fn publish_cell(
        &mut self,
        id: String,
        run: bool,
        finish: Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pending_destructive_pull.is_some() {
            if run {
                self.controls.advance = 0;
                if self.pending_close {
                    self.cancel_pending_close(window, cx);
                }
                self.message =
                    Some("Wait for the Google Drive pull to finish before running a cell.".into());
                cx.notify();
            } else {
                finish(self, window, cx);
            }
            return;
        }
        if self.publishing || !self.pending_replacements.is_empty() {
            if self.pending_close {
                self.cancel_pending_close(window, cx);
            }
            return;
        }
        let Some(field) = self.fields.get(&id) else {
            finish(self, window, cx);
            return;
        };
        let draft = field.input.read(cx).value().to_string();
        if id.is_empty() && draft.trim().is_empty() {
            finish(self, window, cx);
            return;
        }
        let dirty = field.dirty(&id, cx);
        if !run && !dirty {
            finish(self, window, cx);
            return;
        }
        if composing(&field.input, window, cx) {
            if self.pending_close {
                self.cancel_pending_close(window, cx);
            }
            return;
        }
        let run_id = run.then(|| uuid::Uuid::new_v4().to_string());
        let submission = match self.cell(&id) {
            Some(cell) if dirty => {
                let source = if Some(cell.revision) == field.revision
                    && cell.source == field.base.as_ref()
                {
                    draft.clone()
                } else if let Ok(merged) = merge_sources(&field.base, &draft, &cell.source) {
                    merged
                } else {
                    self.show_conflict(&id, Some(cell.source.clone()), Some(cell.revision), cx);
                    return;
                };
                CellSubmission::Edit {
                    cell: id.clone(),
                    revision: cell.revision,
                    source,
                    run: run_id,
                }
            }
            Some(_) => CellSubmission::Run {
                cell: id.clone(),
                revision: field
                    .revision
                    .expect("a clean published cell has an editor revision"),
                request_id: run_id.expect("run requested"),
            },
            None if id.is_empty() => CellSubmission::Add {
                kind: CellKind::Code,
                source: draft.clone(),
                index: None,
                run: run_id,
            },
            None if dirty => {
                self.show_conflict(&id, None, None, cx);
                return;
            }
            None => {
                finish(self, window, cx);
                return;
            }
        };
        if !self.connected() {
            if self.pending_close {
                self.cancel_pending_close(window, cx);
            }
            self.message = Some("Reconnect before publishing your draft.".into());
            cx.notify();
            return;
        }
        self.submit_cell(
            submission,
            Box::new(move |this, accepted, window, cx| {
                if run {
                    this.controls.latest = Some(accepted.id.clone());
                }
                if this.reconcile_publish_reply(&id, draft, accepted, window, cx) {
                    finish(this, window, cx);
                } else if this.pending_close {
                    this.cancel_pending_close(window, cx);
                }
            }),
            window,
            cx,
        );
    }

    pub(crate) fn submit_cell(
        &mut self,
        submission: CellSubmission,
        finish: CellAction,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.pending_destructive_pull.is_some() {
            if self.pending_close {
                self.cancel_pending_close_deferred(cx);
            }
            self.controls.advance = 0;
            self.message = Some(
                "Wait for the Google Drive pull to finish before editing or running cells.".into(),
            );
            cx.notify();
            return;
        }
        #[cfg(test)]
        if self.connection.is_none() && self.test_connected_override {
            self.test_submitted_cells.push(submission);
            if self.test_hold_submitted_cells {
                self.publishing = true;
                self.test_pending_submit_finish = Some(finish);
            }
            return;
        }
        if self.connection.is_none() {
            self.message = Some("Reconnect to the notebook to continue.".into());
            cx.notify();
            return;
        }
        self.publishing = true;
        self.remote(
            move |client| request(&client, Request::SubmitCell { submission }),
            move |this, result, window, cx| this.published(result, finish, window, cx),
            window,
            cx,
        );
    }

    #[cfg(test)]
    pub(crate) fn complete_held_submit_cell_for_test(
        &mut self,
        result: Result<Reply>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let finish = self
            .test_pending_submit_finish
            .take()
            .unwrap_or_else(|| Box::new(|_, _, _, _| {}));
        self.published(result, finish, window, cx);
    }

    #[cfg(test)]
    pub(crate) fn finish_published_for_test(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finish_published(window, cx);
    }

    fn published(
        &mut self,
        result: Result<Reply>,
        finish: CellAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let accepted = match result.and_then(|reply| match reply {
            Reply::AcceptedCell(accepted) => Ok(accepted),
            _ => bail!("The session did not confirm the cell edit."),
        }) {
            Ok(accepted) => accepted,
            Err(error) => {
                let had_pending_close = self.pending_close;
                self.reset_publish();
                // Retain all queued cells in `unpublished_fields` so Save/Close/dirty tracking
                // never silently drops edits whose queue halted on failure.
                let halted: Vec<String> = self
                    .pending_replacements
                    .drain(..)
                    .map(|entry| entry.id)
                    .collect();
                for cell_id in halted {
                    self.sync_field_dirty_flag(&cell_id, cx);
                }
                let active_id = self.active.clone();
                self.sync_field_dirty_flag(&active_id, cx);
                if had_pending_close {
                    self.cancel_pending_close(window, cx);
                }
                if let Some(cell) = self.cell(&self.active).cloned() {
                    self.sync_field(&cell, window, cx);
                }
                self.message = Some(explain(NotebookAction::Edit, &error));
                return;
            }
        };
        self.after_publish = Some(PublishedAction { accepted, finish });
        self.finish_published(window, cx);
    }

    fn reconcile_publish_reply(
        &mut self,
        id: &str,
        submitted: String,
        accepted: AcceptedCell,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let latest = self
            .cell(&accepted.id)
            .filter(|cell| cell.revision > accepted.revision)
            .map(|cell| (cell.revision, cell.source.clone()));
        let Some(field) = self.fields.get_mut(id) else {
            return true;
        };
        let AcceptedCell {
            revision, source, ..
        } = accepted;
        let protected = composing(&field.input, window, cx)
            || field.editor.as_deref().and_then(Editor::prompt).is_some();
        if field.revision.is_some_and(|displayed| displayed > revision) {
            return !protected && !field.dirty(id, cx);
        }
        let keep_input = protected || field.input.read(cx).text() != submitted.as_str();

        let (revision, source) = if id.is_empty() {
            (None, String::new())
        } else if keep_input {
            if source == submitted {
                (Some(revision), source)
            } else {
                // Later typing still uses the text from before the merge.
                (None, submitted)
            }
        } else {
            let (revision, source) = latest.unwrap_or((revision, source));
            (Some(revision), source)
        };
        field.base = Arc::from(source.as_str());
        field.revision = revision;
        field.conflict = None;
        if !keep_input {
            if field.input.read(cx).text() != source.as_str() {
                let offset = field.replace_source_programmatic(&source, window, cx);
                field.lines = visual_line_count(field.input.read(cx));
                field.sync_editor(&source, offset);
                self.lsp.note_document_changed();
            }
        } else {
            self.controls.advance = 0;
        }
        self.sync_field_dirty_flag(id, cx);
        self.note_draft_sync(window, cx);
        !keep_input
    }

    pub(super) fn finish_publish_step(
        &mut self,
        reset_controls: bool,
        after: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.publishing = false;
        if reset_controls {
            self.after_publish = None;
            self.controls.reset_requests();
        }
        after(self, window, cx);
        if !self.publishing {
            self.drain_pending_replacements(window, cx);
        }
    }

    fn finish_published(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(action), Some(state)) = (&self.after_publish, &self.state) else {
            return;
        };
        if state.id != action.accepted.cursor.session {
            let had_pending_close = self.pending_close;
            self.reset_publish();
            let halted: Vec<String> = self
                .pending_replacements
                .drain(..)
                .map(|entry| entry.id)
                .collect();
            for cell_id in halted {
                self.sync_field_dirty_flag(&cell_id, cx);
            }
            if had_pending_close {
                self.cancel_pending_close(window, cx);
            }
            self.message = Some("The session changed while processing the cell edit.".into());
            return;
        }
        if state.event < action.accepted.cursor.sequence {
            return;
        }
        let PublishedAction { accepted, finish } =
            self.after_publish.take().expect("accepted cell action");
        self.finish_publish_step(
            false,
            move |this, window, cx| {
                if this.cell(&accepted.id).is_some() {
                    this.message = None;
                    finish(this, accepted, window, cx);
                } else {
                    if this.pending_close {
                        this.cancel_pending_close(window, cx);
                    }
                    this.message =
                        Some("The cell was deleted while the session processed the edit.".into());
                }
            },
            window,
            cx,
        );
    }

    fn reset_publish(&mut self) {
        self.publishing = false;
        self.after_publish = None;
        self.controls.reset_requests();
    }

    fn show_conflict(
        &mut self,
        id: &str,
        published: Option<String>,
        revision: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        if self.pending_close {
            self.cancel_pending_close_deferred(cx);
        }
        if let Some(field) = self.fields.get_mut(id) {
            field.conflict = Some(Conflict {
                published,
                revision,
            });
        }
        self.remeasure(id);
        self.message = Some("Choose which edits to keep before you continue.".into());
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn plan_resolve_draft_keep_submission(
        &self,
        id: &str,
        cx: &App,
    ) -> Option<CellSubmission> {
        let field = self.fields.get(id)?;
        let conflict_revision = field
            .conflict
            .as_ref()
            .and_then(|conflict| conflict.revision);
        match conflict_revision {
            Some(conflict_rev) => {
                let live_cell = self.cell(id)?;
                let conflict_published = field
                    .conflict
                    .as_ref()
                    .and_then(|conflict| conflict.published.as_deref());
                if live_cell.revision != conflict_rev
                    || conflict_published != Some(live_cell.source.as_str())
                {
                    return None;
                }
                Some(CellSubmission::Edit {
                    cell: id.to_owned(),
                    revision: conflict_rev,
                    source: field.input.read(cx).value().to_string(),
                    run: None,
                })
            }
            None if self.cell(id).is_some() => None,
            None => Some(CellSubmission::Add {
                kind: field.kind,
                source: field.input.read(cx).value().to_string(),
                index: None,
                run: None,
            }),
        }
    }

    pub fn resolve_draft(
        &mut self,
        id: &str,
        take_draft: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.publishing || !self.pending_replacements.is_empty() {
            return;
        }
        if !self.fields.contains_key(id) {
            return;
        }
        if take_draft && self.block_if_destructive_drive_pull_active("keeping your edits", cx) {
            return;
        }
        if take_draft && !self.connected() {
            self.message = Some("Reconnect to Python before keeping your edits.".into());
            cx.notify();
            return;
        }
        let conflict_revision = self
            .fields
            .get(id)
            .and_then(|field| field.conflict.as_ref())
            .and_then(|conflict| conflict.revision);
        let Some(conflict_rev) = conflict_revision else {
            // Defense-in-depth: if the cell was restored (e.g. delete + undo) while this
            // conflict still had `revision == None`, reconcile with the live cell rather
            // than submitting `Add` (which would create a duplicate) or discarding it.
            if let Some(live_cell) = self.cell(id).cloned() {
                if !take_draft {
                    let Some(field) = self.fields.get_mut(id) else {
                        return;
                    };
                    field.conflict = None;
                    field.revision = Some(live_cell.revision);
                    field.base = Arc::from(live_cell.source.as_str());
                    let offset = field.replace_source_programmatic(&live_cell.source, window, cx);
                    field.lines = visual_line_count(field.input.read(cx));
                    field.sync_editor(&live_cell.source, offset);
                    self.lsp.note_document_changed();
                    self.message = None;
                    self.sync_field_dirty_flag(id, cx);
                    self.remeasure(id);
                    if self.active == id {
                        self.note_draft_sync(window, cx);
                    }
                    cx.notify();
                    return;
                }
                if let Some(field) = self.fields.get_mut(id) {
                    field.conflict = Some(Conflict {
                        published: Some(live_cell.source),
                        revision: Some(live_cell.revision),
                    });
                }
                self.remeasure(id);
                self.message = Some(
                    "This cell was restored. Review the latest version before keeping your edits."
                        .into(),
                );
                cx.notify();
                return;
            }
            if take_draft {
                let field = &self.fields[id];
                if composing(&field.input, window, cx) {
                    return;
                }
                let kind = field.kind;
                let source = field.input.read(cx).value().to_string();
                let id = id.to_owned();
                self.submit_cell(
                    CellSubmission::Add {
                        kind,
                        source,
                        index: None,
                        run: None,
                    },
                    Box::new(move |this, accepted, window, cx| {
                        if this.fields.get(&id).is_some_and(|field| {
                            field.input.read(cx).text() == accepted.source.as_str()
                        }) {
                            this.discard_deleted(&id, window, cx);
                        }
                    }),
                    window,
                    cx,
                );
            } else {
                self.discard_deleted(id, window, cx);
            }
            return;
        };
        if !take_draft {
            let latest = self
                .cell(id)
                .map(|cell| (cell.revision, cell.source.clone()));
            let Some(field) = self.fields.get_mut(id) else {
                return;
            };
            let conflict = field
                .conflict
                .take()
                .expect("published conflict has a revision");
            let published = conflict.published.expect("published conflict has source");
            let (revision, source) = latest.unwrap_or((conflict_rev, published));
            field.revision = Some(revision);
            field.base = Arc::from(source.as_str());
            let offset = field.replace_source_programmatic(&source, window, cx);
            field.lines = visual_line_count(field.input.read(cx));
            field.sync_editor(&source, offset);
            self.lsp.note_document_changed();
            self.message = None;
            self.sync_field_dirty_flag(id, cx);
            self.remeasure(id);
            if self.active == id {
                self.note_draft_sync(window, cx);
            }
            cx.notify();
            return;
        }
        let field = &self.fields[id];
        if composing(&field.input, window, cx) {
            return;
        }
        let Some(live_cell) = self.cell(id).cloned() else {
            if let Some(field) = self.fields.get_mut(id) {
                field.conflict = Some(Conflict {
                    published: None,
                    revision: None,
                });
            }
            self.remeasure(id);
            self.message = Some("This cell was deleted while resolving the conflict.".into());
            cx.notify();
            return;
        };
        let conflict_published = self
            .fields
            .get(id)
            .and_then(|field| field.conflict.as_ref())
            .and_then(|conflict| conflict.published.as_deref());
        if live_cell.revision != conflict_rev
            || conflict_published != Some(live_cell.source.as_str())
        {
            if let Some(field) = self.fields.get_mut(id) {
                field.conflict = Some(Conflict {
                    published: Some(live_cell.source),
                    revision: Some(live_cell.revision),
                });
            }
            self.remeasure(id);
            self.message = Some(
                "Another edit arrived on this cell. Review the latest version before keeping your edits."
                    .into(),
            );
            cx.notify();
            return;
        }
        let draft = self.fields[id].input.read(cx).value().to_string();
        let target_id = id.to_owned();
        let submitted = draft.clone();
        self.message = None;
        self.submit_cell(
            CellSubmission::Edit {
                cell: target_id.clone(),
                revision: conflict_rev,
                source: draft,
                run: None,
            },
            Box::new(move |this, accepted, window, cx| {
                this.reconcile_publish_reply(&target_id, submitted, accepted, window, cx);
                this.remeasure(&target_id);
            }),
            window,
            cx,
        );
    }

    fn discard_deleted(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_deleted_cell_state(id);
        if self.active == id {
            self.active.clear();
            self.reconcile_rows();
            self.enter_now(EMPTY_CELL, true, true, window, cx);
        } else {
            self.reconcile_rows();
        }
        self.message = None;
        self.note_draft_sync(window, cx);
        cx.notify();
    }

    fn notebook_surface_focused(&self, window: &Window, cx: &App) -> bool {
        let pane_focused = self
            .shell
            .pane_focus
            .as_ref()
            .is_some_and(|pane| pane.contains_focused(window, cx));
        let overlay_focused =
            self.palette
                .as_ref()
                .is_some_and(|palette| palette.has_focus(window, cx))
                || self
                    .find_bar
                    .as_ref()
                    .is_some_and(|bar| bar.has_focus(window, cx))
                || self.stdin_input.as_ref().is_some_and(|(_, _, input)| {
                    input.read(cx).focus_handle(cx).is_focused(window)
                })
                || self
                    .sql_into_edit
                    .as_ref()
                    .is_some_and(|edit| edit.input.read(cx).focus_handle(cx).is_focused(window))
                || self.plot_lightbox.is_some();
        !pane_focused && !overlay_focused && !self.agents.has_focus(window, cx)
    }

    fn sync_cell_collapse(&mut self, cell: &Cell) {
        if cell.collapsed {
            self.collapsed_cells.insert(cell.id.clone());
        } else {
            self.collapsed_cells.remove(&cell.id);
        }
        if cell.output_collapsed {
            self.collapsed_outputs.insert(cell.id.clone());
        } else {
            self.collapsed_outputs.remove(&cell.id);
        }
    }

    pub fn is_cell_collapsed(&self, id: &str) -> bool {
        self.collapsed_cells.contains(id)
    }

    pub fn is_output_collapsed(&self, id: &str) -> bool {
        self.collapsed_outputs.contains(id)
    }

    pub fn set_cell_collapsed(&mut self, id: &str, collapsed: bool, cx: &mut Context<Self>) {
        if id.is_empty() {
            return;
        }
        if self.block_if_destructive_drive_pull_active("changing cell collapse state", cx) {
            return;
        }
        let changed = if collapsed {
            if self.editing_markdown.as_deref() == Some(id) {
                self.editing_markdown = None;
            }
            self.collapsed_cells.insert(id.to_owned())
        } else {
            self.collapsed_cells.remove(id)
        };
        if changed {
            self.keep_position(id);
            if let Some(connection) = &self.connection {
                let client = connection.client();
                let cell_id = id.to_owned();
                cx.background_spawn(async move {
                    let _ = request(
                        &client,
                        Request::SetCellCollapsed {
                            id: cell_id,
                            collapsed: Some(collapsed),
                            output_collapsed: None,
                        },
                    );
                })
                .detach();
            } else {
                #[cfg(test)]
                if self.test_connected_override {
                    self.test_commands.push(Request::SetCellCollapsed {
                        id: id.to_owned(),
                        collapsed: Some(collapsed),
                        output_collapsed: None,
                    });
                }
            }
            self.remeasure(id);
            cx.notify();
        }
    }

    pub fn toggle_cell_collapsed(&mut self, id: &str, cx: &mut Context<Self>) {
        let collapsed = !self.is_cell_collapsed(id);
        self.set_cell_collapsed(id, collapsed, cx);
    }

    pub fn toggle_output_collapsed(&mut self, id: &str, cx: &mut Context<Self>) {
        if id.is_empty() {
            return;
        }
        if self.block_if_destructive_drive_pull_active("changing output collapse state", cx) {
            return;
        }
        self.keep_position(id);
        if self.controls.compact.remove(id) && !self.collapsed_outputs.contains(id) {
            self.remeasure(id);
            cx.notify();
            return;
        }
        let output_collapsed = if self.collapsed_outputs.remove(id) {
            false
        } else {
            self.collapsed_outputs.insert(id.to_owned());
            true
        };
        if let Some(connection) = &self.connection {
            let client = connection.client();
            let cell_id = id.to_owned();
            cx.background_spawn(async move {
                let _ = request(
                    &client,
                    Request::SetCellCollapsed {
                        id: cell_id,
                        collapsed: None,
                        output_collapsed: Some(output_collapsed),
                    },
                );
            })
            .detach();
        } else {
            #[cfg(test)]
            if self.test_connected_override {
                self.test_commands.push(Request::SetCellCollapsed {
                    id: id.to_owned(),
                    collapsed: None,
                    output_collapsed: Some(output_collapsed),
                });
            }
        }
        self.remeasure(id);
        cx.notify();
    }

    fn copied_cells(&self, cx: &App) -> Vec<YankedCell> {
        self.selection()
            .filter_map(|i| self.rows.get(i).and_then(|id| self.cell(id)))
            .map(|cell| YankedCell {
                kind: cell.kind,
                source: self.fields.get(&cell.id).map_or_else(
                    || cell.source.clone(),
                    |field| field.input.read(cx).value().to_string(),
                ),
            })
            .collect()
    }

    pub fn yank_cell(&mut self, cx: &mut Context<Self>) {
        let copied = self.copied_cells(cx);
        cx.set_global(SharedCellClipboard(copied));
        self.pending_yank = false;
        cx.notify();
    }

    pub fn yanked_cell(&self, cx: &App) -> Option<YankedCell> {
        cx.try_global::<SharedCellClipboard>()?.0.first().cloned()
    }

    pub fn paste_cell(&mut self, above: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(clip) = cx.try_global::<SharedCellClipboard>() else {
            return;
        };
        let cells = clip
            .0
            .iter()
            .map(|c| (c.kind, c.source.clone()))
            .collect::<Vec<_>>();
        if cells.is_empty() {
            return;
        }
        self.send_block(BlockAction::Paste { above, cells }, window, cx);
    }

    pub fn split_active_cell(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.active.clone();
        self.split_cell(&id, window, cx);
    }

    pub fn split_cell(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.inherited_cell(id) {
            return;
        }
        self.pending_delete = false;
        self.pending_yank = false;
        self.pending_fold = false;
        let Some(cell) = self.cell(id) else {
            return;
        };
        let kind = cell.kind;
        let cursor = self
            .fields
            .get(id)
            .map(|field| field.input.read(cx).cursor())
            .unwrap_or(0);
        if self.block_if_destructive_drive_pull_active("splitting a cell", cx) {
            return;
        }
        if !self.connected() {
            self.message = Some("Reconnect to Python before splitting a cell.".into());
            cx.notify();
            return;
        }
        let target_id = id.to_owned();
        self.publish(
            false,
            Box::new(move |this, window, cx| {
                let Some(cell) = this.cell(&target_id) else {
                    return;
                };
                let revision = cell.revision;
                let offset = cursor.min(cell.source.len());
                let split_id = target_id.clone();
                this.remote(
                    move |client| {
                        request(
                            &client,
                            Request::SplitCell {
                                id: split_id,
                                offset,
                                expected_revision: Some(revision),
                            },
                        )
                    },
                    move |this, result, window, cx| match result {
                        Ok(Reply::Cell(added)) => {
                            if kind == CellKind::Markdown {
                                this.editing_markdown = Some(added.id.clone());
                            }
                            this.enter_now(&added.id, true, true, window, cx);
                        }
                        Ok(_) => {}
                        Err(error) => {
                            this.message = Some(explain(NotebookAction::Edit, &error));
                            cx.notify();
                        }
                    },
                    window,
                    cx,
                );
            }),
            window,
            cx,
        );
    }

    pub fn merge_active_cell_below(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let top_id = self.active.clone();
        self.merge_cell_below(&top_id, window, cx);
    }

    pub fn merge_cell_below(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.inherited_cell(id) {
            return;
        }
        self.pending_delete = false;
        self.pending_yank = false;
        self.pending_fold = false;
        let top_id = id.to_owned();
        let row = self.row(&top_id);
        let has_below = self.state.as_ref().is_some_and(|state| {
            state.cells.get(row).is_some_and(|c| c.id == top_id)
                && state.cells.get(row + 1).is_some()
        });
        if !has_below {
            return;
        }
        if self.block_if_destructive_drive_pull_active("merging cells", cx) {
            return;
        }
        if !self.connected() {
            self.message = Some("Reconnect to Python before merging cells.".into());
            cx.notify();
            return;
        }
        self.publish(
            false,
            Box::new(move |this, window, cx| {
                let Some(cell) = this.cell(&top_id) else {
                    return;
                };
                let revision = cell.revision;
                let merge_id = top_id.clone();
                this.remote(
                    move |client| {
                        request(
                            &client,
                            Request::MergeCells {
                                id: merge_id,
                                expected_revision: Some(revision),
                            },
                        )
                    },
                    move |this, result, _, cx| {
                        if let Err(error) = result {
                            this.message = Some(explain(NotebookAction::Edit, &error));
                            cx.notify();
                        }
                    },
                    window,
                    cx,
                );
            }),
            window,
            cx,
        );
    }

    pub(crate) fn apply_cell_text_replacement(
        &mut self,
        id: &str,
        new_source: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_cell_text_replacement_with_run(id, new_source, false, window, cx);
    }

    pub(crate) fn apply_cell_text_replacement_with_run(
        &mut self,
        id: &str,
        new_source: String,
        run: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.inherited_cell(id) {
            return;
        }
        self.ensure_field(id, window, cx);
        let (base_text, base_revision) = self
            .fields
            .get(id)
            .map(|field| (field.base.clone(), field.revision))
            .unwrap_or_else(|| (Arc::from(""), None));
        if let Some(field) = self.fields.get_mut(id) {
            let offset = replace_source(&field.input, &new_source, window, cx);
            field.edit_generation = field.edit_generation.wrapping_add(1);
            field.lines = visual_line_count(field.input.read(cx));
            field.sync_editor(&new_source, offset);
            self.lsp.note_document_changed();
        }
        let dirty = self.sync_field_dirty_flag(id, cx);
        self.local_draft_generation = self.local_draft_generation.wrapping_add(1);
        if dirty
            && (self.close_after_draft || self.pending_close || self.active_close_attempt.is_some())
        {
            self.cancel_pending_close_deferred(cx);
        }
        self.remeasure(id);
        if self.active == id {
            self.note_draft(window, cx);
        }
        if self.connected() && self.cell(id).is_some() {
            if let Some(existing) = self
                .pending_replacements
                .iter_mut()
                .find(|entry| entry.id == id)
            {
                existing.source = new_source;
                existing.run |= run;
            } else {
                self.pending_replacements.push_back(PendingCellReplacement {
                    id: id.to_owned(),
                    base_text,
                    base_revision,
                    source: new_source,
                    run,
                });
            }
            self.drain_pending_replacements(window, cx);
        }
        cx.notify();
    }

    fn prepare_replacement_submission(
        &mut self,
        next: PendingCellReplacement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(CellSubmission, String, String, bool)> {
        if self.inherited_cell(&next.id) {
            return None;
        }
        let Some(cell) = self.cell(&next.id).cloned() else {
            if self
                .fields
                .get(&next.id)
                .is_some_and(|f| f.dirty(&next.id, cx))
            {
                self.show_conflict(&next.id, None, None, cx);
            }
            return None;
        };
        let revision = cell.revision;
        let resolved_source =
            if next.base_revision == Some(revision) && cell.source == next.base_text.as_ref() {
                next.source.clone()
            } else if let Ok(merged) = merge_sources(&next.base_text, &next.source, &cell.source) {
                merged
            } else {
                self.show_conflict(&next.id, Some(cell.source.clone()), Some(revision), cx);
                return None;
            };
        let same_source = cell.source == resolved_source;
        if same_source && !next.run {
            if let Some(field) = self.fields.get_mut(&next.id)
                && field.input.read(cx).text() == next.source.as_str()
            {
                field.base = Arc::from(resolved_source.as_str());
                field.revision = Some(revision);
                field.conflict = None;
                if field.input.read(cx).text() != resolved_source.as_str() {
                    let offset = field.replace_source_programmatic(&resolved_source, window, cx);
                    field.lines = visual_line_count(field.input.read(cx));
                    field.sync_editor(&resolved_source, offset);
                }
            }
            self.sync_field_dirty_flag(&next.id, cx);
            if self.active == next.id {
                self.note_draft_sync(window, cx);
            }
            return None;
        }
        let run = next.run;
        let run_id = run.then(|| uuid::Uuid::new_v4().to_string());
        let cell_id = next.id;
        let local_submitted = next.source;
        let submission = if same_source {
            CellSubmission::Run {
                cell: cell_id.clone(),
                revision,
                request_id: run_id.expect("run requested"),
            }
        } else {
            CellSubmission::Edit {
                cell: cell_id.clone(),
                revision,
                source: resolved_source,
                run: run_id,
            }
        };
        Some((submission, cell_id, local_submitted, run))
    }

    fn advance_same_cell_replacement_base(
        &mut self,
        edit_id: &str,
        submitted: &str,
        accepted: &AcceptedCell,
    ) {
        if let Some(queued) = self
            .pending_replacements
            .iter_mut()
            .find(|entry| entry.id == edit_id)
        {
            if accepted.source == submitted {
                queued.base_revision = Some(accepted.revision);
                queued.base_text = Arc::from(accepted.source.as_str());
            } else {
                queued.base_revision = None;
                queued.base_text = Arc::from(submitted);
            }
        }
    }

    pub(crate) fn drain_pending_replacements(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        #[cfg(test)]
        {
            self.drain_calls += 1;
        }
        while !self.publishing && self.connected() && self.pending_destructive_pull.is_none() {
            let Some(next) = self.pending_replacements.pop_front() else {
                break;
            };
            let Some((submission, edit_id, submitted, run)) =
                self.prepare_replacement_submission(next, window, cx)
            else {
                continue;
            };
            self.submit_cell(
                submission,
                Box::new(move |this, accepted, window, cx| {
                    if run {
                        this.controls.latest = Some(accepted.id.clone());
                    }
                    // Advance a queued replacement's base_revision ONLY when the immediately
                    // preceding accepted replacement came from the same cell's earlier edit.
                    this.advance_same_cell_replacement_base(&edit_id, &submitted, &accepted);
                    this.reconcile_publish_reply(&edit_id, submitted, accepted, window, cx);
                }),
                window,
                cx,
            );
            break;
        }
    }

    pub fn restart_and_run_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.block_if_destructive_drive_pull_active("restarting and running all cells", cx) {
            return;
        }
        self.publish_all_unpublished(
            Box::new(|this, window, cx| {
                this.command(Request::RestartAndRunAll, window, cx);
            }),
            window,
            cx,
        );
    }

    pub(crate) fn is_colab_attached(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| state.backend.is_colab())
    }

    pub(crate) fn refresh_colab_runtimes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.connection_client() else {
            return;
        };
        let py = self
            .state
            .as_ref()
            .map(|s| s.python.clone())
            .filter(|p| !p.as_os_str().is_empty());
        let bg = cx
            .background_executor()
            .spawn(async move { client.colab_runtimes(py.as_deref()) });
        cx.spawn_in(window, async move |weak, cx| {
            let result = bg.await;
            let _ = weak.update_in(cx, |this, _, cx| {
                if let Ok(runtimes) = result {
                    this.colab_runtimes = runtimes;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn switch_backend(
        &mut self,
        target: turbobook::colab::KernelTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.connected() {
            self.message = Some("Connect to a notebook session before switching kernels.".into());
            cx.notify();
            return;
        }
        let status_msg = match &target {
            turbobook::colab::KernelTarget::Sandbox => {
                "Starting a restricted local container…".to_owned()
            }
            turbobook::colab::KernelTarget::Local { .. } => {
                "Switching to local Python kernel…".to_owned()
            }
            turbobook::colab::KernelTarget::ColabExisting { runtime_name } => {
                format!("Attaching to Colab runtime {runtime_name}…")
            }
            turbobook::colab::KernelTarget::ColabNew {
                variant,
                accelerator,
                shape,
            } => format!(
                "Provisioning {}…",
                turbobook::colab::format_backend_label(variant, accelerator, shape)
            ),
        };
        self.colab_loading = true;
        self.message = Some(status_msg);
        cx.notify();
        self.request_remote(
            move |client| request(&client, Request::SwitchBackend { target }),
            move |this, result, window, cx| {
                this.colab_loading = false;
                match result {
                    Ok(Reply::Snapshot(snapshot)) => {
                        let stale = this
                            .state
                            .as_ref()
                            .is_some_and(|old| old.id == snapshot.id && old.event > snapshot.event);
                        let label = snapshot
                            .backend
                            .display_label()
                            .unwrap_or_else(|| "Local Python".to_owned());
                        if !stale {
                            this.receive(snapshot, window, cx);
                        }
                        this.variables_panel.reset();
                        this.maybe_refresh_variables(window, cx);
                        this.message = Some(format!("Kernel switched to {label}"));
                        this.refresh_colab_runtimes(window, cx);
                    }
                    Ok(_) => {
                        this.message = Some("Unexpected backend switch reply.".into());
                    }
                    Err(err) => {
                        this.message = Some(format!("Colab switch failed: {err:#}"));
                    }
                }
                cx.notify();
            },
            window,
            cx,
        );
    }

    pub(crate) fn connect_colab_default(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prefs = crate::preferences::Preferences::current(cx);
        let spec = turbobook::colab::parse_accelerator_spec(
            &prefs.default_colab_accelerator,
            prefs.colab_high_mem,
        )
        .unwrap_or_else(|_| turbobook::colab::ColabRuntimeSpec::gpu("T4", prefs.colab_high_mem));
        self.switch_backend(
            turbobook::colab::KernelTarget::ColabNew {
                variant: spec.variant,
                accelerator: spec.accelerator,
                shape: spec.shape,
            },
            window,
            cx,
        );
    }

    pub(crate) fn terminate_colab_runtime(
        &mut self,
        runtime_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(client) = self.connection_client() else {
            return;
        };
        let py = self
            .state
            .as_ref()
            .map(|s| s.python.clone())
            .filter(|p| !p.as_os_str().is_empty());
        let name_for_bg = runtime_name.clone();
        self.message = Some(format!("Terminating Colab runtime {runtime_name}…"));
        cx.notify();
        let bg = cx
            .background_executor()
            .spawn(async move { client.stop_colab_runtime(py.as_deref(), &name_for_bg) });
        cx.spawn_in(window, async move |weak, cx| {
            let result = bg.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                match result {
                    Ok(deleted) => {
                        this.colab_runtimes.retain(|rt| rt.name != deleted);
                        this.message = Some(format!("Terminated {deleted}"));
                        if this.state.as_ref().and_then(|s| s.backend.runtime_name())
                            == Some(deleted.as_str())
                        {
                            this.switch_backend(
                                turbobook::colab::KernelTarget::Local { python: None },
                                window,
                                cx,
                            );
                        }
                    }
                    Err(err) => {
                        this.message = Some(format!("Failed to terminate runtime: {err:#}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn insert_mount_drive_cell(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.block_if_destructive_drive_pull_active("inserting a cell", cx) {
            return;
        }
        let source = "from google.colab import drive\ndrive.mount('/content/drive')\n".to_owned();
        let index = self.positions_index_after_active();
        self.publish(
            false,
            Box::new(move |this, window, cx| {
                this.submit_cell(
                    CellSubmission::Add {
                        kind: CellKind::Code,
                        source,
                        index,
                        run: None,
                    },
                    Box::new(|_, _, _, _| {}),
                    window,
                    cx,
                );
            }),
            window,
            cx,
        );
    }

    pub(crate) fn upload_file_to_colab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_colab_attached() {
            self.message = Some("Attach to a Google Colab runtime first.".into());
            cx.notify();
            return;
        }
        let result = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Upload File to Colab (/content/)".into()),
        });
        cx.spawn_in(window, async move |weak, cx| {
            let Ok(Ok(Some(paths))) = result.await else {
                return;
            };
            let Some(local_path) = paths.into_iter().next() else {
                return;
            };
            let filename = local_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("upload.bin")
                .to_owned();
            let remote_path = format!("content/{filename}");
            let _ = weak.update_in(cx, |this, window, cx| {
                this.message = Some(format!("Uploading {filename} to Colab…"));
                cx.notify();
                this.request_remote(
                    move |client| {
                        client
                            .colab_upload(local_path, remote_path)
                            .map(Reply::ColabTransfer)
                    },
                    move |this, result, _, cx| {
                        match result {
                            Ok(Reply::ColabTransfer(report)) => {
                                this.message = Some(format!(
                                    "Uploaded /{} ({} bytes)",
                                    report.remote_path, report.bytes
                                ));
                            }
                            Ok(_) => {}
                            Err(err) => {
                                this.message = Some(format!("Colab upload failed: {err:#}"));
                            }
                        }
                        cx.notify();
                    },
                    window,
                    cx,
                );
            });
        })
        .detach();
    }

    pub fn undo_structure(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.publish_all_unpublished(
            Box::new(|this, window, cx| {
                this.command(Request::UndoStructure, window, cx);
            }),
            window,
            cx,
        );
    }

    pub fn redo_structure(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.publish_all_unpublished(
            Box::new(|this, window, cx| {
                this.command(Request::RedoStructure, window, cx);
            }),
            window,
            cx,
        );
    }

    pub fn save_clean(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.block_if_destructive_drive_pull_active("saving this notebook", cx) {
            return;
        }
        if !self.connected() || self.state.is_none() {
            self.message = Some("Reconnect to Python before saving this notebook.".into());
            cx.notify();
            return;
        }
        self.publish_all_unpublished(
            Box::new(|this, window, cx| {
                this.choose_save_with_options(false, None, true, window, cx);
            }),
            window,
            cx,
        );
    }

    fn has_unhydrated_outputs(&self) -> bool {
        self.state.as_ref().is_some_and(|state| {
            state.cells.iter().any(|cell| {
                cell.outputs.is_empty()
                    && self
                        .cell_outputs
                        .get(&cell.id)
                        .is_some_and(|range| range.count > 0)
            })
        })
    }

    pub fn export_as(&mut self, format: ExportFormat, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(format, ExportFormat::Ipynb | ExportFormat::Html)
            && !self.connected()
            && self.has_unhydrated_outputs()
        {
            self.message =
                Some("Reconnect to Python before exporting full notebook outputs.".into());
            cx.notify();
            return;
        }
        let directory = self
            .path
            .as_deref()
            .filter(|_| self.remote.is_none())
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .or_else(std::env::home_dir)
            .unwrap_or_else(|| PathBuf::from("."));
        let stem = self
            .path
            .as_deref()
            .and_then(Path::file_stem)
            .and_then(|s| s.to_str())
            .unwrap_or("Untitled");
        let suggested = format!("{stem}.{}", format.extension());
        let answer = cx.prompt_for_new_path(&directory, Some(&suggested));
        let title = stem.to_owned();
        cx.spawn_in(window, async move |weak, cx| {
            let Ok(answer) = answer.await else { return };
            let dest = match answer {
                Ok(Some(path)) => path,
                Ok(None) => return,
                Err(error) => {
                    let _ = weak.update_in(cx, |this, _, cx| {
                        this.message = Some(explain(NotebookAction::ChooseFile, &error));
                        cx.notify();
                    });
                    return;
                }
            };
            let Ok(spec) = weak.update_in(cx, |this, _, cx| this.collect_export_spec(&title, cx))
            else {
                return;
            };
            let export_dest = dest.clone();
            let result = cx
                .background_spawn(async move { write_export_file(&export_dest, format, spec) })
                .await;
            let _ = weak.update_in(cx, |this, window, cx| match result {
                Ok(()) => {
                    crate::bookmarks::record(&dest, cx);
                    this.message = None;
                    let name = dest
                        .file_name()
                        .unwrap_or(dest.as_os_str())
                        .to_string_lossy();
                    this.show_timed_notice(format!("Exported {name}"), window, cx);
                    cx.notify();
                }
                Err(error) => {
                    this.message = Some(format!("Export failed: {error:#}"));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn collect_export_spec(&self, title: &str, cx: &App) -> ExportSpec {
        let local_source = self
            .path
            .clone()
            .filter(|p| self.remote.is_none() && p.is_file());
        let client = self.connection_client();
        let mut cells = Vec::new();
        if let Some(state) = &self.state {
            for cell in &state.cells {
                let source = self
                    .fields
                    .get(&cell.id)
                    .map(|f| f.input.read(cx).value().to_string())
                    .unwrap_or_else(|| cell.source.clone());
                let source_edited = source != cell.source;
                let has_outputs = !cell.outputs.is_empty()
                    || self
                        .cell_outputs
                        .get(&cell.id)
                        .is_some_and(|range| range.count > 0);
                let mut stored = StoredCell::new_with_kind(cell.kind, source);
                stored.id.clone_from(&cell.id);
                let published_rev = cell.revision.max(1);
                let has_existing_result = cell.result_revision.is_some() || has_outputs;
                let (export_source_rev, export_result_rev) = if source_edited && has_existing_result
                {
                    let preferred = published_rev.saturating_add(1);
                    let export_source_rev = if cell.result_revision == Some(preferred) {
                        preferred.checked_add(1).unwrap_or(preferred - 1)
                    } else {
                        preferred
                    };
                    (export_source_rev, cell.result_revision)
                } else {
                    (cell.revision, cell.result_revision)
                };
                stored.set_source_revision(export_source_rev);
                if let Some(result_rev) = export_result_rev {
                    if let Some(actor) = cell.result_actor.as_ref() {
                        stored.record_result(result_rev, actor);
                    } else {
                        stored.set_result_revision(result_rev);
                    }
                } else if source_edited && has_outputs {
                    // Imported/untracked outputs whose source was edited locally have no
                    // `result_actor`, so mark `result_revision = 0 != source_revision` for
                    // HTML stale-output warnings without fabricating an ipynb actor.
                    stored.set_result_revision(0);
                }
                if let Some(exec_count) = cell.exec_count {
                    stored
                        .meta
                        .insert("exec_count".into(), serde_json::Value::from(exec_count));
                }
                if let Some(exec_ms) = cell.exec_ms {
                    stored
                        .meta
                        .insert("exec_ms".into(), serde_json::Value::from(exec_ms));
                }
                if cell.kind == CellKind::Sql {
                    stored.set_sql_connection(cell.sql_connection.clone());
                    stored.set_sql_into(cell.sql_into.clone());
                }
                stored.set_collapsed(self.collapsed_cells.contains(&cell.id) || cell.collapsed);
                stored.set_output_collapsed(
                    self.collapsed_outputs.contains(&cell.id) || cell.output_collapsed,
                );
                if let Some(view) = &cell.cell_view {
                    let ipynb = stored
                        .meta
                        .entry("ipynb".to_owned())
                        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
                    if let Some(obj) = ipynb.as_object_mut() {
                        obj.insert("cellView".into(), serde_json::Value::String(view.clone()));
                    }
                }
                let output_range = self.cell_outputs.get(&cell.id).cloned();
                let inline_outputs = cell.outputs.clone();
                cells.push(ExportCellSpec {
                    stored,
                    output_range,
                    inline_outputs,
                });
            }
        }
        if let Some(field) = self.fields.get(EMPTY_CELL) {
            let draft = field.input.read(cx).value().to_string();
            if !draft.trim().is_empty() {
                cells.push(ExportCellSpec {
                    stored: StoredCell::new_with_kind(CellKind::Code, draft),
                    output_range: None,
                    inline_outputs: Vec::new(),
                });
            }
        }
        ExportSpec {
            title: title.to_owned(),
            local_source,
            client,
            cells,
        }
    }

    #[cfg(test)]
    pub(crate) fn collect_live_cells(&self, cx: &App) -> Vec<StoredCell> {
        self.collect_export_spec("", cx)
            .cells
            .into_iter()
            .map(|cell| cell.stored)
            .collect()
    }

    fn show_timed_notice(&mut self, text: String, window: &Window, cx: &mut Context<Self>) {
        let timer = cx.background_executor().timer(Duration::from_secs(4));
        let task = cx.spawn_in(window, async move |weak, cx| {
            timer.await;
            let _ = weak.update_in(cx, |this, _, cx| {
                this.saved_notice = None;
                cx.notify();
            });
        });
        self.saved_notice = Some((text, task));
    }

    pub fn enter(&mut self, id: &str, insert: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.source_readonly(id) {
            return;
        }
        self.cancel_cell_keys();
        self.controls.reading = None;
        if self.active != id {
            let target = id.to_owned();
            let initial_focus = window.focused(cx);
            self.publish(
                false,
                Box::new(move |this, window, cx| {
                    let focus = window.focused(cx) == initial_focus
                        || this.notebook_surface_focused(window, cx);
                    this.enter_with_focus(&target, insert, true, focus, window, cx);
                }),
                window,
                cx,
            );
        } else {
            self.enter_with_focus(id, insert, false, true, window, cx);
        }
    }

    pub(crate) fn enter_now(
        &mut self,
        id: &str,
        insert: bool,
        reveal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.enter_with_focus(id, insert, reveal, true, window, cx);
    }

    pub(crate) fn active_cell_focus_handle(&self, cx: &App) -> FocusHandle {
        if !self.inherited_cell(&self.active)
            && let Some(field) = self.fields.get(&self.active)
            && (field.kind != CellKind::Markdown
                || self.editing_markdown.as_deref() == Some(self.active.as_str()))
        {
            field.input.read(cx).focus_handle(cx)
        } else {
            self.focus.clone()
        }
    }

    pub(crate) fn focus_active_cell(&self, window: &mut Window, cx: &mut App) {
        self.active_cell_focus_handle(cx).focus(window, cx);
    }

    pub(crate) fn enter_with_focus(
        &mut self,
        id: &str,
        insert: bool,
        reveal: bool,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.inherited_cell(id) {
            return;
        }
        if let Some(old) = self
            .editing_markdown
            .as_deref()
            .filter(|editing| *editing != id)
            .map(str::to_owned)
        {
            self.editing_markdown = None;
            self.remeasure(&old);
        }
        self.ensure_field(id, window, cx);
        let Some(field) = self.fields.get_mut(id) else {
            return;
        };
        let is_preview_markdown =
            field.kind == CellKind::Markdown && self.editing_markdown.as_deref() != Some(id);
        let (source, offset, handle) = {
            let input = field.input.read(cx);
            (input.value(), input.cursor(), input.focus_handle(cx))
        };
        let insert = insert || self.editing_mode == EditingMode::Standard;
        let editor = field.editor_mut();
        editor.sync(&source, offset, insert);
        editor.position(offset, insert);
        self.active = id.into();
        self.cancel_cell_keys();
        self.controls.reading = None;
        self.lsp.clear_popups();
        if self.collapsed_cells.remove(id) {
            self.remeasure(id);
        }
        if reveal && !self.row_visible(self.row(id)) {
            self.scroll.scroll_to(ListOffset {
                item_ix: self.row(id),
                offset_in_item: px(0.),
            });
        }
        if focus {
            if is_preview_markdown {
                self.focus.focus(window, cx);
            } else {
                handle.focus(window, cx);
            }
        }
        self.note_draft_sync(window, cx);
        cx.notify();
    }

    pub fn select_cell_command_mode(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_select_cell(id) {
            return;
        }
        self.cancel_cell_keys();
        self.lsp.clear_popups();
        if self.active != id || (self.connected() && !id.is_empty()) {
            let target = id.to_owned();
            self.publish(
                false,
                Box::new(move |this, window, cx| {
                    if let Some(editing) = this.editing_markdown.take() {
                        this.remeasure(&editing);
                    }
                    this.ensure_field(&target, window, cx);
                    this.active = target;
                    this.focus.focus(window, cx);
                    this.note_draft_sync(window, cx);
                    cx.notify();
                }),
                window,
                cx,
            );
        } else {
            if let Some(editing) = self.editing_markdown.take() {
                self.remeasure(&editing);
            }
            self.focus.focus(window, cx);
            cx.notify();
        }
    }

    pub fn edit_markdown(
        &mut self,
        id: &str,
        insert: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.source_readonly(id) {
            return;
        }
        self.pending_delete = false;
        if self.active != id {
            let target = id.to_owned();
            let initial_focus = window.focused(cx);
            self.publish(
                false,
                Box::new(move |this, window, cx| {
                    let focus = window.focused(cx) == initial_focus
                        || this.notebook_surface_focused(window, cx);
                    this.editing_markdown = Some(target.clone());
                    this.remeasure(&target);
                    this.enter_with_focus(&target, insert, true, focus, window, cx);
                }),
                window,
                cx,
            );
        } else {
            self.editing_markdown = Some(id.to_owned());
            self.remeasure(id);
            self.enter_with_focus(id, insert, false, true, window, cx);
        }
    }

    pub fn finish_markdown_edit(
        &mut self,
        id: &str,
        advance: bool,
        focus_command: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.editing_markdown.as_deref() == Some(id) {
            self.editing_markdown = None;
            self.remeasure(id);
        }
        let target_id = id.to_owned();
        let finish: Action = Box::new(move |this, window, cx| {
            if advance {
                let row = this.row(&target_id);
                let last = this.rows.len().saturating_sub(1);
                let next = row.saturating_add(1).min(last);
                if let Some(next_id) = this.rows.get(next).cloned() {
                    this.ensure_field(&next_id, window, cx);
                    this.active = next_id;
                    if !this.row_visible(next) {
                        this.scroll.scroll_to(ListOffset {
                            item_ix: next,
                            offset_in_item: px(0.),
                        });
                    }
                }
            }
            if focus_command {
                this.focus.focus(window, cx);
            }
            cx.notify();
        });
        let dirty = self.fields.get(id).is_some_and(|field| field.dirty(id, cx));
        if self.connected() && dirty && self.active == id {
            self.publish(false, finish, window, cx);
        } else {
            finish(self, window, cx);
        }
    }

    pub fn reveal_row(&self, id: &str, cx: &mut Context<Self>) {
        if let Some(&row) = self.positions.get(id) {
            self.scroll.scroll_to(ListOffset {
                item_ix: row,
                offset_in_item: px(0.),
            });
            cx.notify();
        }
    }

    fn navigate_to_cell(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.rows.get(row).cloned() else {
            return;
        };
        if !self.can_select_cell(&id) {
            return;
        }
        self.ensure_field(&id, window, cx);
        let viewport = self.scroll.viewport_bounds();
        let bounds = self.scroll.bounds_for_item(row);
        if let Some(bounds) = bounds {
            let top = bounds.top();
            let visible = bounds.size.height.min(px(80.)).min(viewport.size.height);
            if top < viewport.top() {
                self.scroll.scroll_by(top - viewport.top());
            } else if top + visible > viewport.bottom() {
                self.scroll.scroll_by(top + visible - viewport.bottom());
            }
        } else {
            self.scroll.scroll_to(ListOffset {
                item_ix: row,
                offset_in_item: px(0.),
            });
        }
        self.active = id;
        cx.notify();
    }

    pub(crate) fn row_visible(&self, row: usize) -> bool {
        self.scroll.bounds_for_item(row).is_some_and(|bounds| {
            let viewport = self.scroll.viewport_bounds();
            bounds.bottom() > viewport.top() && bounds.top() < viewport.bottom()
        })
    }

    pub fn click_source(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.inherited_cell(id) {
            self.select_cell_command_mode(id, window, cx);
        } else {
            self.enter(id, true, window, cx);
        }
    }

    pub fn run_cell(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.inherited_cell(id) {
            return;
        }
        if self.cell(id).is_some_and(|c| c.kind == CellKind::Markdown) {
            self.finish_markdown_edit(id, false, true, window, cx);
            return;
        }
        if self.block_if_destructive_drive_pull_active("running a cell", cx) {
            return;
        }
        if !self.connected() {
            self.message = Some("Reconnect to Python before running a cell.".into());
            cx.notify();
            return;
        }
        if self.active == id {
            self.publish(true, Box::new(|_, _, _| {}), window, cx);
        } else {
            let id = id.to_owned();
            self.publish(
                false,
                Box::new(move |this, window, cx| {
                    this.enter_with_focus(&id, false, false, false, window, cx);
                    if this.active == id
                        && !this.cell(&id).is_some_and(|c| c.kind == CellKind::Markdown)
                    {
                        this.publish(true, Box::new(|_, _, _| {}), window, cx);
                    }
                }),
                window,
                cx,
            );
        }
    }

    pub fn row(&self, id: &str) -> usize {
        self.positions
            .get(id)
            .copied()
            .unwrap_or_else(|| self.rows.len().saturating_sub(1))
    }

    fn cell_count(&self) -> usize {
        self.state.as_ref().map_or(0, |state| state.cells.len())
    }

    pub fn add_cell(&mut self, index: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        self.add_cell_with_kind(index, CellKind::Code, window, cx);
    }

    pub fn add_cell_with_kind(
        &mut self,
        index: Option<usize>,
        kind: CellKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if index.is_some_and(|row| row < self.inherited_count()) {
            return;
        }
        if self.block_if_destructive_drive_pull_active("adding a cell", cx) {
            return;
        }
        self.pending_delete = false;
        let origin = self.active.clone();
        let focus = window.focused(cx);
        self.publish(
            false,
            Box::new(move |this, window, cx| {
                if !this.connected() {
                    this.message = Some("Reconnect before adding a cell.".into());
                    cx.notify();
                    return;
                }
                this.submit_cell(
                    CellSubmission::Add {
                        kind,
                        source: String::new(),
                        index,
                        run: None,
                    },
                    Box::new(move |this, accepted, window, cx| {
                        if !this.has_draft() && this.active == origin && window.focused(cx) == focus
                        {
                            if kind == CellKind::Markdown {
                                this.editing_markdown = Some(accepted.id.clone());
                            }
                            this.enter_now(&accepted.id, true, true, window, cx);
                        }
                    }),
                    window,
                    cx,
                );
            }),
            window,
            cx,
        );
    }

    pub fn insert_cell_above(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let index = self
            .positions
            .get(id)
            .copied()
            .unwrap_or_else(|| self.cell_count())
            .min(self.cell_count());
        self.add_cell_with_kind(Some(index), CellKind::Code, window, cx);
    }

    pub fn insert_cell_below(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let index = self
            .positions
            .get(id)
            .map(|row| (row + 1).min(self.cell_count()));
        self.add_cell_with_kind(index, CellKind::Code, window, cx);
    }

    pub fn move_cell(
        &mut self,
        id: String,
        target: MoveTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.inherited_cell(&id)
            || (target == MoveTarget::Up && self.row(&id) == self.inherited_count())
        {
            return;
        }
        self.pending_delete = false;
        if self.block_if_destructive_drive_pull_active("moving a cell", cx) {
            return;
        }
        if !self.connected() {
            self.message = Some("Reconnect to Python before moving a cell.".into());
            cx.notify();
            return;
        }
        self.publish(
            false,
            Box::new(move |this, window, cx| {
                let Some(revision) = this.cell(&id).map(|cell| cell.revision) else {
                    return;
                };
                let row = this.row(&id);
                let last = this.cell_count().saturating_sub(1);
                if (target == MoveTarget::Up && row == 0)
                    || (target == MoveTarget::Down && row >= last)
                {
                    return;
                }
                this.command(
                    Request::MoveCell {
                        cell: id,
                        revision,
                        target,
                    },
                    window,
                    cx,
                );
            }),
            window,
            cx,
        );
    }

    pub fn duplicate_cell(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_delete = false;
        if self.block_if_destructive_drive_pull_active("duplicating a cell", cx) {
            return;
        }
        if !self.connected() {
            self.message = Some("Reconnect to Python before duplicating a cell.".into());
            cx.notify();
            return;
        }
        self.publish(
            false,
            Box::new(move |this, window, cx| {
                let Some(revision) = this.cell(&id).map(|cell| cell.revision) else {
                    return;
                };
                let focus_editor = this
                    .fields
                    .get(&this.active)
                    .is_some_and(|field| field.input.read(cx).focus_handle(cx).is_focused(window));
                this.remote(
                    move |client| request(&client, Request::DuplicateCell { cell: id, revision }),
                    move |this, result, window, cx| match result {
                        Ok(Reply::Cell(cell)) => {
                            this.message = None;
                            this.active = cell.id.clone();
                            if cell.kind == CellKind::Markdown {
                                this.editing_markdown = None;
                                this.focus.focus(window, cx);
                            } else if focus_editor && this.cell(&cell.id).is_some() {
                                this.enter_now(&cell.id, false, true, window, cx);
                            }
                        }
                        Ok(_) => {
                            this.message =
                                Some("The session did not confirm duplicating the cell.".into());
                        }
                        Err(error) => this.message = Some(explain(NotebookAction::Edit, &error)),
                    },
                    window,
                    cx,
                );
            }),
            window,
            cx,
        );
    }

    pub fn set_cell_kind(
        &mut self,
        id: &str,
        kind: CellKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.inherited_cell(id) {
            return;
        }
        self.pending_delete = false;
        if id.is_empty() {
            if kind != CellKind::Code {
                self.add_cell_with_kind(None, kind, window, cx);
            }
            return;
        }
        if self.cell(id).is_some_and(|cell| cell.kind == kind) {
            return;
        }
        if self.block_if_destructive_drive_pull_active("changing cell type", cx) {
            return;
        }
        if !self.connected() {
            self.message = Some("Reconnect to Python before changing cell type.".into());
            cx.notify();
            return;
        }
        let target = id.to_owned();
        self.publish(
            false,
            Box::new(move |this, window, cx| {
                let Some((revision, is_empty)) = this
                    .cell(&target)
                    .map(|cell| (cell.revision, cell.source.trim().is_empty()))
                else {
                    return;
                };
                let cell_id = target.clone();
                this.remote(
                    move |client| {
                        request(
                            &client,
                            Request::SetCellKind {
                                cell: cell_id,
                                revision,
                                kind,
                            },
                        )
                    },
                    move |this, result, window, cx| match result {
                        Ok(Reply::Cell(_)) => {
                            this.message = None;
                            if kind == CellKind::Markdown {
                                if is_empty {
                                    this.editing_markdown = Some(target.clone());
                                    this.enter_now(&target, true, false, window, cx);
                                } else {
                                    this.editing_markdown = None;
                                    this.focus.focus(window, cx);
                                }
                            } else if this.editing_markdown.as_deref() == Some(target.as_str()) {
                                this.editing_markdown = None;
                            }
                            this.remeasure(&target);
                        }
                        Ok(_) => {
                            this.message =
                                Some("The session did not confirm changing cell type.".into());
                        }
                        Err(error) => this.message = Some(explain(NotebookAction::Edit, &error)),
                    },
                    window,
                    cx,
                );
            }),
            window,
            cx,
        );
    }

    pub fn clear_outputs(
        &mut self,
        cell: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if cell.as_deref().is_some_and(|id| self.inherited_cell(id)) {
            return;
        }
        if self.block_if_destructive_drive_pull_active("clearing outputs", cx) {
            return;
        }
        if !self.connected() {
            self.message = Some("Reconnect to Python before clearing outputs.".into());
            cx.notify();
            return;
        }
        self.command(Request::ClearOutputs { cell }, window, cx);
    }

    pub fn run_range(
        &mut self,
        scope: RunScope,
        cell: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.block_if_destructive_drive_pull_active("running cells", cx) {
            return;
        }
        if !self.connected() {
            self.message = Some("Reconnect to Python before running a cell.".into());
            cx.notify();
            return;
        }
        self.publish_all_unpublished(
            Box::new(move |this, window, cx| {
                let request_id = uuid::Uuid::new_v4().to_string();
                this.command(
                    Request::RunRange {
                        scope,
                        cell,
                        request_id,
                        expected_cells: None,
                    },
                    window,
                    cx,
                );
            }),
            window,
            cx,
        );
    }

    pub fn restart_kernel(
        &mut self,
        python: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.connected() {
            if let Some(path) = python {
                self.connect(Some(path), window, cx);
            } else {
                self.message = Some("Reconnect to Python before restarting the kernel.".into());
                cx.notify();
            }
            return;
        }
        self.command(Request::RestartKernel { python }, window, cx);
    }

    pub fn switch_interpreter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(feature = "mac-app-store")]
        {
            let _ = window;
            self.message = Some(
                "Mac App Store builds run inside the sandbox with the bundled Python or Google Colab."
                    .into(),
            );
            cx.notify();
        }
        #[cfg(not(feature = "mac-app-store"))]
        {
            let result = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
                files: true,
                directories: false,
                multiple: false,
                prompt: Some("Choose Python 3.12 or later".into()),
            });
            cx.spawn_in(window, async move |weak, cx| {
                let Ok(result) = result.await else { return };
                let _ = weak.update_in(cx, |this, window, cx| match result {
                    Ok(Some(paths)) => {
                        if let Some(path) = paths.into_iter().next() {
                            this.restart_kernel(Some(path), window, cx);
                        }
                    }
                    Err(error) => {
                        this.message = Some(explain(NotebookAction::ChooseFile, &error));
                        cx.notify();
                    }
                    Ok(None) => {}
                });
            })
            .detach();
        }
    }

    pub fn delete_cell(
        &mut self,
        id: String,
        revision: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.inherited_cell(&id) {
            return;
        }
        if self.block_if_destructive_drive_pull_active("deleting a cell", cx) {
            return;
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            "Delete this cell?",
            None,
            &["Delete Cell", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |weak, cx| {
            if answer.await.ok() != Some(0) {
                return;
            }
            let _ = weak.update_in(cx, |this, window, cx| {
                this.delete_cell_immediate(id, revision, false, window, cx);
            });
        })
        .detach();
    }

    pub(crate) fn capture_field_snapshot(&self, id: &str, cx: &App) -> Option<FieldSnapshot> {
        self.fields.get(id).map(|field| FieldSnapshot {
            editor_entity_id: field.input.entity_id(),
            text: field.input.read(cx).value().to_string(),
            edit_generation: field.edit_generation,
        })
    }

    pub(crate) fn field_matches_snapshot(
        &self,
        id: &str,
        snapshot: &FieldSnapshot,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let Some(field) = self.fields.get(id) else {
            return false;
        };
        if field.input.entity_id() != snapshot.editor_entity_id
            || field.edit_generation != snapshot.edit_generation
        {
            return false;
        }
        let input = field.input.clone();
        if composing(&input, window, cx) {
            return false;
        }
        input.read(cx).text() == snapshot.text.as_str()
    }

    pub(crate) fn reset_widget_client_identity(&mut self) {
        self.widget_client_id = uuid::Uuid::new_v4().to_string();
    }

    pub(crate) fn has_in_flight_cell_or_draft_work(&self) -> bool {
        self.publishing
            || self.after_publish.is_some()
            || !self.pending_replacements.is_empty()
            || self.sending_draft
    }

    pub(crate) fn has_pending_cell_submission(&self) -> bool {
        self.publishing || self.after_publish.is_some() || !self.pending_replacements.is_empty()
    }

    pub(crate) fn block_if_destructive_drive_pull_active(
        &mut self,
        action_desc: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.pending_destructive_pull.is_some() {
            self.message = Some(format!(
                "Wait for the Google Drive pull to finish before {action_desc}."
            ));
            cx.notify();
            true
        } else {
            false
        }
    }

    pub(crate) fn begin_drive_sync_with_operation_id(
        &mut self,
        operation_id: String,
    ) -> Option<u64> {
        if self.drive_sync_in_flight() {
            return None;
        }
        self.next_drive_sync_id = self.next_drive_sync_id.wrapping_add(1).max(1);
        let sync_id = self.next_drive_sync_id;
        self.active_drive_sync_id = Some(sync_id);
        self.active_drive_sync_operation_id = Some(operation_id);
        self.active_drive_sync_transport_lost = false;
        self.active_drive_sync_recovery_epoch = None;
        self.active_drive_sync_confirmed_event = None;
        self.active_drive_sync_observed_competing = false;
        self.active_drive_sync_pending_probe_generation = None;
        self.active_drive_sync_delayed_busy_probe_event = None;
        self.prune_stale_deferred_drive_status();
        Some(sync_id)
    }

    pub(crate) fn mark_drive_sync_transport_lost(&mut self, sync_id: Option<u64>) -> bool {
        let Some(sync_id) = sync_id else {
            return false;
        };
        if self.active_drive_sync_id == Some(sync_id) {
            self.active_drive_sync_transport_lost = true;
            self.active_drive_sync_recovery_epoch =
                Some(crate::connection::next_subscription_epoch());
            self.active_drive_sync_pending_probe_generation = None;
            self.active_drive_sync_delayed_busy_probe_event = None;
            self.prune_stale_deferred_drive_status();
            true
        } else {
            false
        }
    }

    pub(crate) fn clear_drive_sync(&mut self, sync_id: Option<u64>) -> bool {
        let Some(sync_id) = sync_id else {
            return false;
        };
        if self.active_drive_sync_id == Some(sync_id) {
            self.active_drive_sync_id = None;
            self.active_drive_sync_operation_id = None;
            self.active_drive_sync_transport_lost = false;
            self.active_drive_sync_recovery_epoch = None;
            self.active_drive_sync_confirmed_event = None;
            self.active_drive_sync_observed_competing = false;
            self.active_drive_sync_pending_probe_generation = None;
            self.active_drive_sync_delayed_busy_probe_event = None;
            self.prune_stale_deferred_drive_status();
            true
        } else {
            false
        }
    }

    pub(crate) fn begin_local_drive_push(&mut self) -> Option<u64> {
        if self.drive_sync_in_flight() {
            return None;
        }
        self.next_drive_sync_id = self.next_drive_sync_id.wrapping_add(1).max(1);
        let push_id = self.next_drive_sync_id;
        self.active_local_drive_push_id = Some(push_id);
        Some(push_id)
    }

    pub(crate) fn clear_local_drive_push(&mut self, push_id: Option<u64>) -> bool {
        let Some(push_id) = push_id else {
            return false;
        };
        if self.active_local_drive_push_id == Some(push_id) {
            self.active_local_drive_push_id = None;
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub(crate) fn begin_pending_destructive_drive_pull(
        &mut self,
        cx: &App,
    ) -> Option<(u64, HashMap<String, FieldSnapshot>)> {
        self.begin_pending_destructive_drive_pull_with_operation_id(
            uuid::Uuid::new_v4().to_string(),
            cx,
        )
    }

    pub(crate) fn begin_pending_destructive_drive_pull_with_operation_id(
        &mut self,
        operation_id: String,
        cx: &App,
    ) -> Option<(u64, HashMap<String, FieldSnapshot>)> {
        if self.pending_destructive_pull.is_some() {
            return None;
        }
        self.next_destructive_pull_id = self.next_destructive_pull_id.wrapping_add(1).max(1);
        let pull_id = self.next_destructive_pull_id;
        let drafts = self.snapshot_local_drafts_for_pull(cx);
        let session_id = self
            .connection_session_id()
            .map(str::to_owned)
            .or_else(|| self.state.as_ref().map(|s| s.id.clone()));
        let server_path = self.state.as_ref().and_then(|s| s.path.clone());
        let path = self.path.clone().or_else(|| server_path.clone());
        let initiated_epoch = crate::connection::next_subscription_epoch();
        self.draft_timer.take();
        self.pending_destructive_pull = Some(PendingDestructiveDrivePull {
            id: pull_id,
            operation_id,
            session_id,
            path,
            server_path,
            disconnected: false,
            initiated_epoch,
            recovery_epoch: None,
            confirmed_started_at_event: None,
            observed_competing_sync: false,
            pending_status_probe_generation: None,
            last_delayed_busy_probe_event: None,
            drafts: drafts.clone(),
        });
        self.prune_stale_deferred_drive_status();
        Some((pull_id, drafts))
    }

    pub(crate) fn mark_pending_destructive_drive_pull_disconnected(
        &mut self,
        pull_id: Option<u64>,
    ) -> bool {
        let Some(pull_id) = pull_id else {
            return false;
        };
        if let Some(pending) = &mut self.pending_destructive_pull
            && pending.id == pull_id
        {
            pending.disconnected = true;
            pending.recovery_epoch = Some(crate::connection::next_subscription_epoch());
            pending.pending_status_probe_generation = None;
            pending.last_delayed_busy_probe_event = None;
            self.prune_stale_deferred_drive_status();
            true
        } else {
            false
        }
    }

    pub(crate) fn mark_pending_destructive_drive_pull_awaiting_confirmation(
        &mut self,
        pull_id: Option<u64>,
    ) -> bool {
        let Some(pull_id) = pull_id else {
            return false;
        };
        if let Some(pending) = &mut self.pending_destructive_pull
            && pending.id == pull_id
        {
            pending.disconnected = true;
            pending.recovery_epoch = Some(crate::connection::next_subscription_epoch());
            pending.pending_status_probe_generation = None;
            pending.last_delayed_busy_probe_event = None;
            self.prune_stale_deferred_drive_status();
            true
        } else {
            false
        }
    }

    pub(crate) fn clear_pending_destructive_drive_pull(&mut self, pull_id: Option<u64>) -> bool {
        let Some(pull_id) = pull_id else {
            return false;
        };
        if self
            .pending_destructive_pull
            .as_ref()
            .is_some_and(|pending| pending.id == pull_id)
        {
            self.pending_destructive_pull = None;
            self.prune_stale_deferred_drive_status();
            true
        } else {
            false
        }
    }

    pub(crate) fn field_confirmed_for_destructive_pull_discard(
        &self,
        id: &str,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let Some(snapshot) = self
            .pending_destructive_pull
            .as_ref()
            .and_then(|pending| pending.drafts.get(id))
        else {
            return false;
        };
        self.field_matches_snapshot(id, snapshot, window, cx)
    }

    pub fn delete_cell_immediate(
        &mut self,
        id: String,
        revision: u64,
        keep_command_mode: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.inherited_cell(&id) {
            return;
        }
        if self.block_if_destructive_drive_pull_active("deleting a cell", cx) {
            return;
        }
        self.pending_delete = false;
        let row = self.row(&id);
        let delete_snapshot = self.capture_field_snapshot(&id, cx);
        let cell = id.clone();
        self.remote(
            move |client| request(&client, Request::Delete { cell, revision }),
            move |this, result, window, cx| {
                this.finish_delete_cell_reply(
                    &id,
                    row,
                    revision,
                    keep_command_mode,
                    delete_snapshot,
                    result,
                    window,
                    cx,
                );
            },
            window,
            cx,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_delete_cell_reply(
        &mut self,
        id: &str,
        row: usize,
        deleted_revision: u64,
        keep_command_mode: bool,
        delete_snapshot: Option<FieldSnapshot>,
        result: Result<Reply>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(_) => {
                // If a newer restored cell already exists (e.g. delete followed by undo
                // before this late Delete reply arrived), ignore the stale Delete reply
                // completely BEFORE comparing editor identities so it neither wipes the
                // restored cell nor resets its reconciled conflict preview.
                if self
                    .cell(id)
                    .is_some_and(|cell| cell.revision > deleted_revision)
                {
                    return;
                }
                // Only remove the field if the same editor entity still holds the exact
                // pre-delete text, has unchanged edit_generation, and has no active IME
                // composition; otherwise retain local edits as a deleted-cell conflict
                // (or ignore a stale reply targeting a replaced/restored editor).
                if let Some(current_input) = self.fields.get(id).map(|field| field.input.clone()) {
                    let is_composing = composing(&current_input, window, cx);
                    let current_entity_id = current_input.entity_id();
                    let current_text = current_input.read(cx).value();
                    let (retain_as_conflict, ignore_stale_reply) = match &delete_snapshot {
                        Some(snapshot) if current_entity_id != snapshot.editor_entity_id => {
                            let field = &self.fields[id];
                            let edited = field.dirty(id, cx)
                                || field.edit_generation != 0
                                || is_composing
                                || current_text.as_ref() != snapshot.text.as_str();
                            (edited, !edited)
                        }
                        Some(snapshot) => {
                            let field = &self.fields[id];
                            let mutated = field.edit_generation != snapshot.edit_generation
                                || current_text.as_ref() != snapshot.text.as_str()
                                || is_composing;
                            (mutated, false)
                        }
                        None => {
                            let field = &self.fields[id];
                            let mutated =
                                field.edit_generation != 0 || field.dirty(id, cx) || is_composing;
                            (mutated, false)
                        }
                    };
                    if ignore_stale_reply {
                        return;
                    }
                    if retain_as_conflict {
                        if let Some(field) = self.fields.get_mut(id) {
                            field.revision = None;
                            field.conflict = Some(Conflict {
                                published: None,
                                revision: None,
                            });
                        }
                        self.unpublished_fields.insert(id.to_owned());
                        self.local_draft_generation = self.local_draft_generation.wrapping_add(1);
                        self.reconcile_rows();
                        self.remeasure(id);
                        self.note_draft_sync(window, cx);
                        return;
                    }
                }
                self.clear_deleted_cell_state(id);
                if self.active == id {
                    self.active.clear();
                    self.reconcile_rows();
                    let remaining: Vec<&String> =
                        self.rows.iter().filter(|row_id| *row_id != id).collect();
                    let next_id = remaining
                        .get(row.min(remaining.len().saturating_sub(1)))
                        .map(|row_id| (*row_id).clone())
                        .unwrap_or_else(|| EMPTY_CELL.into());
                    if keep_command_mode {
                        self.ensure_field(&next_id, window, cx);
                        self.active = next_id;
                        self.focus.focus(window, cx);
                    } else {
                        self.enter_now(&next_id, next_id.is_empty(), false, window, cx);
                    }
                } else {
                    self.reconcile_rows();
                }
                self.note_draft_sync(window, cx);
            }
            Err(error) => self.message = Some(explain(NotebookAction::Delete, &error)),
        }
    }

    pub fn refresh_editing_mode(&mut self, cx: &App) {
        let mode = EditingMode::current(cx);
        if self.editing_mode == mode {
            return;
        }
        self.editing_mode = mode;
        if mode == EditingMode::Vim
            && let Some(field) = self.fields.get_mut(&self.active)
        {
            let (source, offset) = {
                let input = field.input.read(cx);
                (input.value(), input.cursor())
            };
            field.editor_mut().sync(&source, offset, true);
        }
        self.remeasure(&self.active);
    }

    pub fn source_enter(&mut self, action: &Enter, window: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = self.fields.get(&self.active) else {
            return;
        };
        if !field.input.read(cx).focus_handle(cx).is_focused(window)
            || composing(&field.input, window, cx)
        {
            return;
        }
        self.refresh_editing_mode(cx);
        if self.lsp.popover.is_some() && !action.secondary && !action.shift {
            self.accept_completion(None, window, cx);
        } else if self.editing_mode == EditingMode::Vim && self.active_prompt().is_some() {
            self.vim_key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                window,
                cx,
            );
        } else if action.secondary || action.shift {
            self.run_selected(
                if action.shift {
                    Destination::Next
                } else {
                    Destination::Stay
                },
                window,
                cx,
            );
        } else {
            return;
        }
        cx.stop_propagation();
    }

    pub fn source_move_up(&mut self, _: &MoveUp, window: &mut Window, cx: &mut Context<Self>) {
        if self.lsp.popover.is_some()
            && self
                .fields
                .get(&self.active)
                .is_some_and(|f| f.input.read(cx).focus_handle(cx).is_focused(window))
        {
            if let Some(popover) = self.lsp.popover.as_mut() {
                popover.move_selection(-1);
            }
            cx.notify();
            cx.stop_propagation();
        }
    }

    pub fn source_move_down(&mut self, _: &MoveDown, window: &mut Window, cx: &mut Context<Self>) {
        if self.lsp.popover.is_some()
            && self
                .fields
                .get(&self.active)
                .is_some_and(|f| f.input.read(cx).focus_handle(cx).is_focused(window))
        {
            if let Some(popover) = self.lsp.popover.as_mut() {
                popover.move_selection(1);
            }
            cx.notify();
            cx.stop_propagation();
        }
    }

    pub fn source_tab(&mut self, _: &IndentInline, window: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = self.fields.get(&self.active) else {
            return;
        };
        if !field.input.read(cx).focus_handle(cx).is_focused(window)
            || composing(&field.input, window, cx)
        {
            return;
        }
        if self.lsp.popover.is_some() {
            self.accept_completion(None, window, cx);
            cx.stop_propagation();
            return;
        }
        let active_is_code = self
            .cell(&self.active)
            .is_none_or(|cell| cell.kind == CellKind::Code);
        if active_is_code
            && (self.editing_mode == EditingMode::Standard || self.active_mode() == Mode::Insert)
        {
            let input = field.input.read(cx);
            if crate::completion::should_tab_trigger_completion(&input.value(), input.cursor()) {
                self.trigger_completion(window, cx);
                cx.stop_propagation();
            }
        }
    }

    pub(crate) fn open_plot_lightbox(
        &mut self,
        plot: crate::output::Plot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.plot_lightbox.is_none() {
            self.plot_lightbox_return_focus = window.focused(cx);
        }
        self.plot_lightbox = Some(plot);
        self.plot_lightbox_focus.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn close_plot_lightbox(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.plot_lightbox.take().is_some() {
            if let Some(prior) = self.plot_lightbox_return_focus.take() {
                prior.focus(window, cx);
            } else {
                self.focus_active_cell(window, cx);
            }
            cx.notify();
        }
    }

    pub fn source_escape(&mut self, _: &Escape, window: &mut Window, cx: &mut Context<Self>) {
        if self.plot_lightbox.is_some() {
            self.close_plot_lightbox(window, cx);
            cx.stop_propagation();
        } else if self.sql_into_edit.is_some() {
            self.cancel_sql_into(cx);
            cx.stop_propagation();
        } else if self.lsp.popover.is_some() {
            self.dismiss_completion_popover(cx);
            cx.stop_propagation();
        } else if self.lsp.hover.is_some() {
            self.dismiss_hover_popup(cx);
            cx.stop_propagation();
        }
    }

    pub fn keyboard(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        let modifiers = key.modifiers;
        let no_mods =
            !modifiers.control && !modifiers.alt && !modifiers.platform && !modifiers.shift;
        if self.plot_lightbox.is_some() {
            if key.key == "escape" && no_mods {
                self.close_plot_lightbox(window, cx);
            }
            window.prevent_default();
            cx.stop_propagation();
            return;
        }
        if self.branch_dialog_open() && self.palette.is_none() {
            if self.review_key(event, window, cx) {
                cx.stop_propagation();
                window.prevent_default();
            } else if key.key == "escape" && no_mods {
                self.dismiss_branches(window, cx);
                cx.stop_propagation();
                window.prevent_default();
            }
            return;
        }
        if self.controls.overlay.is_some() {
            if key.key == "escape" && no_mods {
                self.dismiss_inspector(window, cx);
            } else if key.key == "end"
                || key.key == "home"
                || key.key == "down"
                || key.key == "up"
                || key.key == "pagedown"
                || key.key == "pageup"
            {
                self.scroll_inspector(&key.key, window, cx);
            } else if matches!(key.key.as_str(), "tab" | "enter" | "space") || modifiers.platform {
                return;
            }
            window.prevent_default();
            cx.stop_propagation();
            return;
        }
        if self.sql_into_edit.is_some() && key.key == "escape" && no_mods {
            self.cancel_sql_into(cx);
            window.prevent_default();
            cx.stop_propagation();
            return;
        }
        self.refresh_editing_mode(cx);
        let Some(field) = self.fields.get(&self.active) else {
            return;
        };
        let field_focused = field.input.read(cx).focus_handle(cx).is_focused(window);
        let vim = self.editing_mode == EditingMode::Vim;
        let active_is_markdown = self
            .cell(&self.active)
            .is_some_and(|cell| cell.kind == CellKind::Markdown);
        let active_is_code = self
            .cell(&self.active)
            .is_none_or(|cell| cell.kind == CellKind::Code);
        if !field_focused && !self.focus.is_focused(window) {
            return;
        }
        if event.is_held
            && (key.key == "enter" && (!field_focused || !no_mods)
                || !field_focused
                    && matches!(key.key.as_str(), "d" | "p" | "a" | "b" | "u" | "y" | "z"))
        {
            window.prevent_default();
            cx.stop_propagation();
            return;
        }
        if field_focused && self.lsp.popover.is_some() {
            match key.key.as_str() {
                "up" if no_mods => {
                    if let Some(popover) = self.lsp.popover.as_mut() {
                        popover.move_selection(-1);
                    }
                    cx.notify();
                    window.prevent_default();
                    cx.stop_propagation();
                    return;
                }
                "down" if no_mods => {
                    if let Some(popover) = self.lsp.popover.as_mut() {
                        popover.move_selection(1);
                    }
                    cx.notify();
                    window.prevent_default();
                    cx.stop_propagation();
                    return;
                }
                "enter" | "tab" if no_mods => {
                    self.accept_completion(None, window, cx);
                    window.prevent_default();
                    cx.stop_propagation();
                    return;
                }
                "escape" if no_mods => {
                    self.dismiss_completion_popover(cx);
                    window.prevent_default();
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }
        if self.lsp.hover.is_some() && key.key == "escape" && no_mods {
            self.dismiss_hover_popup(cx);
            window.prevent_default();
            cx.stop_propagation();
            return;
        }
        if !(!field_focused && no_mods && key.key == "d") && self.pending_delete {
            self.pending_delete = false;
            cx.notify();
        }
        if !(!field_focused && no_mods && key.key == "y") && self.pending_yank {
            self.pending_yank = false;
            cx.notify();
        }
        if !(!field_focused && no_mods && matches!(key.key.as_str(), "z" | "c" | "o" | "a"))
            && self.pending_fold
        {
            self.pending_fold = false;
            cx.notify();
        }
        if vim && field_focused && self.active_prompt().is_some() {
            if let Some(edit_key) = editor_key(event)
                && !modifiers.platform
            {
                self.vim_key(edit_key, window, cx);
            } else {
                return;
            }
        } else if field_focused && composing(&field.input, window, cx) {
            return;
        } else if key.key == "enter" && modifiers.platform && modifiers.alt {
            if let Some(id) = self.controls.latest.clone() {
                self.inspect(Inspector::Output(id), window, cx);
            } else {
                self.message = Some("Run a cell first.".into());
                cx.notify();
            }
        } else if modifiers.platform
            && modifiers.shift
            && !modifiers.control
            && !modifiers.alt
            && key.key.eq_ignore_ascii_case("d")
        {
            if self.cell(&self.active).is_some() {
                let id = self.active.clone();
                if self.controls.anchor.is_some() {
                    let cells = self
                        .copied_cells(cx)
                        .into_iter()
                        .map(|c| (c.kind, c.source))
                        .collect();
                    self.send_block(
                        BlockAction::Paste {
                            above: false,
                            cells,
                        },
                        window,
                        cx,
                    );
                } else {
                    self.duplicate_cell(id, window, cx);
                }
            } else {
                return;
            }
        } else if modifiers.platform
            && modifiers.shift
            && !modifiers.control
            && !modifiers.alt
            && matches!(key.key.as_str(), "-" | "_")
        {
            if self.cell(&self.active).is_some() {
                self.split_active_cell(window, cx);
            } else {
                return;
            }
        } else if modifiers.platform
            && modifiers.shift
            && !modifiers.control
            && !modifiers.alt
            && key.key.eq_ignore_ascii_case("m")
        {
            if self.cell(&self.active).is_some() {
                self.merge_active_cell_below(window, cx);
            } else {
                return;
            }
        } else if key.key == "enter"
            && !modifiers.function
            && (modifiers.shift || modifiers.platform || modifiers.control || modifiers.alt)
        {
            self.run_selected(
                if modifiers.alt {
                    Destination::Insert
                } else if modifiers.shift {
                    Destination::Next
                } else {
                    Destination::Stay
                },
                window,
                cx,
            );
        } else if modifiers.platform {
            return;
        } else if modifiers.control
            && key.key == "c"
            && let Some(id) = self.state.as_ref().and_then(|state| state.active.clone())
        {
            self.command(Request::Interrupt { id }, window, cx);
        } else if field_focused
            && (!vim || self.active_mode() == Mode::Normal)
            && ((modifiers.control && key.key == "d")
                || (no_mods && key.key == "escape" && !self.lsp.pending_go))
        {
            let id = self.active.clone();
            if active_is_markdown {
                self.finish_markdown_edit(&id, false, true, window, cx);
            } else if self.connected() {
                self.publish(
                    false,
                    Box::new(move |this, window, cx| {
                        if this.active == id && this.notebook_surface_focused(window, cx) {
                            this.focus.focus(window, cx);
                            cx.notify();
                        }
                    }),
                    window,
                    cx,
                );
            } else {
                self.focus.focus(window, cx);
                cx.notify();
            }
        } else if !field_focused {
            match key.key.as_str() {
                "escape" if no_mods => {
                    self.cancel_cell_keys();
                    cx.notify();
                }
                "?" | "/" if key.key == "?" || modifiers.shift => {
                    self.inspect(Inspector::Keys, window, cx)
                }
                "space" | " " if no_mods => {
                    self.inspect(Inspector::Output(self.active.clone()), window, cx)
                }
                "u" if no_mods => self.send_block(BlockAction::Undo, window, cx),
                "enter" | "i" if no_mods => {
                    let insert = key.key == "i";
                    let id = self.active.clone();
                    if self.collapsed_cells.remove(&id) {
                        self.remeasure(&id);
                    }
                    if active_is_markdown {
                        self.edit_markdown(&id, insert || !vim, window, cx);
                    } else {
                        self.enter(&id, insert, window, cx);
                    }
                }
                "a" if no_mods && self.pending_fold => {
                    self.pending_fold = false;
                    let id = self.active.clone();
                    self.toggle_cell_collapsed(&id, cx);
                }
                "a" if no_mods => {
                    let id = self.rows[*self.selection().end()].clone();
                    self.insert_cell_below(&id, window, cx);
                }
                "b" if no_mods => {
                    let id = self.rows[*self.selection().start()].clone();
                    self.insert_cell_above(&id, window, cx);
                }
                "d" if no_mods
                    && self.cell(&self.active).is_some()
                    && !self.inherited_selection() =>
                {
                    if self.pending_delete {
                        self.pending_delete = false;
                        self.send_block(BlockAction::Delete, window, cx);
                    } else {
                        self.pending_delete = true;
                        cx.notify();
                    }
                }
                "y" if no_mods && self.cell(&self.active).is_some() => {
                    if self.pending_yank {
                        self.yank_cell(cx)
                    } else {
                        self.pending_yank = true;
                        cx.notify();
                    }
                }
                "p" if no_mods => {
                    if self.yanked_cell(cx).is_some() {
                        self.paste_cell(false, window, cx);
                    } else {
                        return;
                    }
                }
                "p" | "P" if modifiers.shift && !modifiers.control && !modifiers.alt => {
                    if self.yanked_cell(cx).is_some() {
                        self.paste_cell(true, window, cx);
                    } else {
                        return;
                    }
                }
                "z" if no_mods => {
                    if self.cell(&self.active).is_some() {
                        self.pending_fold = true;
                        cx.notify();
                    } else {
                        return;
                    }
                }
                "c" | "o" if no_mods && self.pending_fold => {
                    self.pending_fold = false;
                    let id = self.active.clone();
                    self.set_cell_collapsed(&id, key.key == "c", cx);
                }
                "o" if no_mods => self.toggle_output_collapsed(&self.active.clone(), cx),
                "m" | "c" | "s" if no_mods => {
                    let to = match key.key.as_str() {
                        "s" => CellKind::Sql,
                        "m" => CellKind::Markdown,
                        _ => CellKind::Code,
                    };
                    if self.controls.anchor.is_some() {
                        self.send_block(BlockAction::Convert { to }, window, cx);
                    } else {
                        self.set_cell_kind(&self.active.clone(), to, window, cx);
                    }
                }
                "j" | "J" | "k" | "K"
                    if modifiers.shift && !modifiers.control && !modifiers.alt =>
                {
                    self.move_selected(key.key.eq_ignore_ascii_case("j"), window, cx);
                }
                "up" | "down" if modifiers.alt && !modifiers.control && !modifiers.shift => {
                    self.move_selected(key.key == "down", window, cx);
                }
                "g" | "G" if !modifiers.alt && !modifiers.control => {
                    self.cancel_cell_keys();
                    let last = modifiers.shift || key.key == "G";
                    self.navigate_to_cell(
                        if last {
                            self.cell_count().saturating_sub(1)
                        } else {
                            0
                        },
                        window,
                        cx,
                    );
                }
                "home" | "end" if no_mods => {
                    self.cancel_cell_keys();
                    let last = key.key == "end";
                    self.navigate_to_cell(
                        if last {
                            self.cell_count().saturating_sub(1)
                        } else {
                            0
                        },
                        window,
                        cx,
                    );
                }
                "j" | "down" | "k" | "up" if !modifiers.control && !modifiers.alt => {
                    self.move_selection(
                        matches!(key.key.as_str(), "j" | "down"),
                        modifiers.shift,
                        window,
                        cx,
                    );
                }
                _ => return,
            }
        } else {
            let trigger_ctrl_space = field_focused
                && active_is_code
                && modifiers.control
                && !modifiers.platform
                && !modifiers.alt
                && !modifiers.shift
                && key.key == "space";
            let trigger_tab = field_focused
                && active_is_code
                && no_mods
                && key.key == "tab"
                && (!vim || self.active_mode() == Mode::Insert)
                && {
                    let input = field.input.read(cx);
                    crate::completion::should_tab_trigger_completion(&input.value(), input.cursor())
                };
            if trigger_ctrl_space || trigger_tab {
                self.trigger_completion(window, cx);
            } else if vim && field_focused && active_is_code && self.active_mode() == Mode::Normal {
                if self.lsp.pending_go {
                    self.lsp.pending_go = false;
                    if no_mods && key.key == "d" {
                        self.trigger_lsp_definition(window, cx);
                    } else if no_mods && key.key == "escape" {
                        // Cancel pending `g` cleanly.
                    } else if let Some(edit_key) = editor_key(event) {
                        self.vim_key(
                            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE),
                            window,
                            cx,
                        );
                        self.vim_key(edit_key, window, cx);
                    } else {
                        return;
                    }
                } else if no_mods && key.key == "g" {
                    self.lsp.pending_go = true;
                } else if (key.key == "K" || (key.key == "k" && modifiers.shift))
                    && !modifiers.control
                    && !modifiers.alt
                    && !modifiers.platform
                {
                    self.trigger_lsp_hover(window, cx);
                } else if let Some(edit_key) = editor_key(event) {
                    self.vim_key(edit_key, window, cx);
                } else {
                    return;
                }
            } else {
                if !vim || self.active_mode() == Mode::Insert && key.key != "escape" {
                    return;
                }
                let Some(edit_key) = editor_key(event) else {
                    return;
                };
                self.vim_key(edit_key, window, cx);
            }
        }
        window.prevent_default();
        cx.stop_propagation();
    }

    fn vim_key(&mut self, key: KeyEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.source_readonly(&self.active) {
            return;
        }
        let active = self.active.clone();
        let Some(field) = self.fields.get_mut(&active) else {
            return;
        };
        let input = field.input.clone();
        let editor = field.editor_mut();
        let previous_mode = editor.mode();
        let search_open = editor.prompt().is_some();
        if previous_mode == Mode::Insert {
            let native = input.read(cx);
            editor.sync(&native.value(), native.cursor(), true);
        }
        let error = editor.key(key).err();
        let next_mode = editor.mode();
        let search_active = editor.prompt().is_some();
        let snapshot = (!search_active).then(|| {
            let source = editor.source();
            let offset = editor.cursor();
            let selection = editor.selection().unwrap_or(offset..offset);
            (source, offset, selection)
        });
        let mut redraw = error.is_some();
        if let Some(error) = error {
            self.message = Some(explain(NotebookAction::Edit, &error));
        }
        if let Some((source, offset, selection)) = snapshot {
            let mut text_changed = false;
            input.update(cx, |input, cx| {
                if input.text() != source.as_str() {
                    text_changed = true;
                    input.replace_all(source, window, cx);
                }
                input.set_selected_range_with_direction(
                    selection.clone(),
                    offset == selection.start,
                    cx,
                );
            });
            if text_changed {
                self.bump_field_edit_generation(&active);
                self.lsp.note_document_changed();
            }
            redraw |= self.note_draft(window, cx);
            if search_open
                && let Some(cell) = self.cell(&active).filter(|cell| {
                    self.fields.get(&active).is_some_and(|field| {
                        field.revision != Some(cell.revision)
                            || field.base.as_ref() != cell.source.as_str()
                    })
                })
            {
                let cell = cell.clone();
                self.sync_field(&cell, window, cx);
            }
        }
        if search_open || search_active {
            self.remeasure(&active);
            redraw = true;
        }
        if redraw || previous_mode != next_mode {
            cx.notify();
        }
    }

    pub(crate) fn snapshot_local_drafts_for_pull(
        &self,
        cx: &App,
    ) -> HashMap<String, FieldSnapshot> {
        let mut drafts = HashMap::new();
        for (id, field) in &self.fields {
            if field.dirty(id, cx) || field.conflict.is_some() {
                drafts.insert(
                    id.clone(),
                    FieldSnapshot {
                        editor_entity_id: field.input.entity_id(),
                        text: field.input.read(cx).value().to_string(),
                        edit_generation: field.edit_generation,
                    },
                );
            }
        }
        drafts
    }

    pub(crate) fn discard_local_drafts_after_pull(
        &mut self,
        pre_pull_drafts: &HashMap<String, FieldSnapshot>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.draft_timer.take();
        let mut to_discard: Vec<(String, Option<(u64, String)>)> = Vec::new();
        for (id, snapshot) in pre_pull_drafts {
            // Only discard edits that STILL match the exact pre-pull snapshot
            // (editor_entity_id, edit_generation, live text) and have no active IME
            // composition; preserve anything typed (including ABA edits) while the
            // download was in flight.
            if self.field_matches_snapshot(id, snapshot, window, cx) {
                let server = self
                    .cell(id)
                    .map(|cell| (cell.revision, cell.source.clone()));
                to_discard.push((id.clone(), server));
            }
        }
        for (id, server) in to_discard {
            self.pending_replacements.retain(|entry| entry.id != id);
            if !id.is_empty() && server.is_none() {
                self.fields.remove(&id);
                self.unpublished_fields.remove(&id);
                if self.editing_markdown.as_deref() == Some(id.as_str()) {
                    self.editing_markdown = None;
                }
                if self.active == id {
                    self.active.clear();
                }
                continue;
            }
            let Some(field) = self.fields.get_mut(&id) else {
                continue;
            };
            field.conflict = None;
            let (revision, source) = match server {
                Some((rev, src)) => (Some(rev), src),
                None => (None, String::new()),
            };
            field.revision = revision;
            field.base = Arc::from(source.as_str());
            let offset = field.replace_source_programmatic(&source, window, cx);
            field.lines = visual_line_count(field.input.read(cx));
            field.sync_editor(&source, offset);
            self.lsp.note_document_changed();
            self.sync_field_dirty_flag(&id, cx);
            self.remeasure(&id);
        }
        let field_ids: Vec<String> = self.fields.keys().cloned().collect();
        for id in field_ids {
            self.sync_field_dirty_flag(&id, cx);
        }
        self.draft_saved = None;
        self.reconcile_rows();
        self.note_draft_sync(window, cx);
    }

    #[cfg(all(test, not(all(target_os = "macos", feature = "mac-app-store"))))]
    pub(crate) fn set_attached_branch_for_test(
        &mut self,
        branch: Option<turbobook::branches::BranchInfo>,
    ) {
        self.branches.attached = branch;
    }

    pub(crate) fn record_saved_notebook_bookmark_and_recent(&self, path: &Path, cx: &mut App) {
        if self.remote.is_none() {
            crate::bookmarks::record_save(path, cx);
            if self.branch_id().is_none() && path.is_file() {
                crate::record_recent_notebook(path, cx);
            }
        }
        crate::refresh_recent(cx);
    }

    pub(crate) fn save_then(
        &mut self,
        after: impl FnOnce(&mut Self, PathBuf, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.block_if_destructive_drive_pull_active("saving this notebook", cx) {
            return;
        }
        if !self.connected() || self.state.is_none() {
            self.message = Some("Reconnect to Python before saving this notebook.".into());
            cx.notify();
            return;
        }
        self.publish_all_unpublished(
            Box::new(move |this, window, cx| {
                let Some(revision) = this.state.as_ref().map(|state| state.revision) else {
                    return;
                };
                let save = Self::save_request(revision, None, false);
                this.remote(
                    move |client| request(&client, save),
                    move |this, result, window, cx| match result {
                        Ok(Reply::Saved { path, .. }) => {
                            this.record_saved_notebook_bookmark_and_recent(&path, cx);
                            this.message = None;
                            after(this, path, window, cx);
                        }
                        Ok(_) => {
                            this.message = Some("The session did not confirm the save.".into());
                        }
                        Err(error) => {
                            this.message = Some(explain(NotebookAction::Save, &error));
                        }
                    },
                    window,
                    cx,
                );
            }),
            window,
            cx,
        );
    }

    pub fn save(
        &mut self,
        save_as: bool,
        close: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let close_attempt = close.then(|| self.begin_close_attempt());
        if self.pending_destructive_pull.is_some() {
            if close_attempt.is_some() {
                self.cancel_pending_close(window, cx);
            }
            self.message = Some(
                "Wait for the Google Drive pull to finish before saving this notebook.".into(),
            );
            cx.notify();
            return;
        }
        if !self.connected() || self.state.is_none() {
            if close_attempt.is_some() {
                self.cancel_pending_close(window, cx);
            }
            self.message = Some("Reconnect to Python before saving this notebook.".into());
            cx.notify();
            return;
        }
        self.publish_all_unpublished(
            Box::new(move |this, window, cx| {
                if let Some(attempt_id) = close_attempt
                    && !this.is_close_attempt_active(attempt_id)
                {
                    return;
                }
                this.choose_save(save_as, close_attempt, window, cx);
            }),
            window,
            cx,
        );
    }

    fn choose_save(
        &mut self,
        save_as: bool,
        close_attempt: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.choose_save_with_options(save_as, close_attempt, false, window, cx);
    }

    fn local_save_directory(&self, cx: &App) -> PathBuf {
        self.path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .or_else(|| self.bound_project_root(cx))
            .or_else(std::env::home_dir)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    fn choose_save_with_options(
        &mut self,
        save_as: bool,
        close_attempt: Option<u64>,
        strip_outputs: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(attempt_id) = close_attempt
            && !self.is_close_attempt_active(attempt_id)
        {
            return;
        }
        if self.remote.is_some() && (save_as || self.path.is_none()) {
            self.choose_remote_save(close_attempt, strip_outputs, window, cx);
            return;
        }
        if save_as || self.path.is_none() {
            let directory = self.local_save_directory(cx);
            let suggested = self
                .path
                .as_deref()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str())
                .unwrap_or("Untitled.tb");
            let answer = cx.prompt_for_new_path(&directory, Some(suggested));
            cx.spawn_in(window, async move |weak, cx| {
                let Ok(answer) = answer.await else {
                    if let Some(attempt_id) = close_attempt {
                        let _ = weak.update_in(cx, |this, window, cx| {
                            if this.is_close_attempt_active(attempt_id) {
                                this.cancel_pending_close(window, cx);
                            }
                        });
                    }
                    return;
                };
                let _ = weak.update_in(cx, |this, window, cx| {
                    if let Some(attempt_id) = close_attempt
                        && !this.is_close_attempt_active(attempt_id)
                    {
                        return;
                    }
                    match answer {
                        Ok(Some(path)) => {
                            crate::bookmarks::record(&path, cx);
                            this.save_snapshot_with_options(
                                Some(path),
                                true,
                                close_attempt,
                                strip_outputs,
                                window,
                                cx,
                            )
                        }
                        Err(error) => {
                            if close_attempt.is_some() {
                                this.cancel_pending_close(window, cx);
                            }
                            this.message = Some(explain(NotebookAction::ChooseFile, &error));
                            cx.notify();
                        }
                        Ok(None) => {
                            if close_attempt.is_some() {
                                this.cancel_pending_close(window, cx);
                            }
                        }
                    }
                });
            })
            .detach();
        } else {
            self.save_snapshot_with_options(None, false, close_attempt, strip_outputs, window, cx);
        }
    }

    fn save_request(revision: u64, path: Option<PathBuf>, overwrite: bool) -> Request {
        Request::Save {
            revision,
            path,
            overwrite,
            strip_outputs: false,
        }
    }

    fn save_snapshot_with_options(
        &mut self,
        path: Option<PathBuf>,
        overwrite: bool,
        close_attempt: Option<u64>,
        strip_outputs: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(attempt_id) = close_attempt
            && !self.is_close_attempt_active(attempt_id)
        {
            return;
        }
        let Some(revision) = self.state.as_ref().map(|state| state.revision) else {
            if close_attempt.is_some() {
                self.cancel_pending_close(window, cx);
            }
            return;
        };
        if !self.connected() {
            if close_attempt.is_some() {
                self.cancel_pending_close(window, cx);
            }
            self.message = Some("Reconnect to Python before saving this notebook.".into());
            cx.notify();
            return;
        }
        let mut save = Self::save_request(revision, path, overwrite);
        if let Request::Save {
            strip_outputs: flag,
            ..
        } = &mut save
        {
            *flag = strip_outputs;
        }
        self.remote(
            move |client| request(&client, save),
            move |this, result, window, cx| this.saved(result, close_attempt, window, cx),
            window,
            cx,
        );
    }

    pub(crate) fn saved(
        &mut self,
        result: Result<Reply>,
        close_attempt: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(Reply::Saved { path, .. }) => {
                self.record_saved_notebook_bookmark_and_recent(&path, cx);
                self.message = None;
                let name = path
                    .file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy();
                self.show_timed_notice(format!("Saved {name}"), window, cx);
                if let Some(attempt_id) = close_attempt {
                    if !self.is_close_attempt_active(attempt_id) {
                        return;
                    }
                    if self.has_live_uncommitted_editor_edits(window, cx) {
                        self.cancel_pending_close(window, cx);
                    } else {
                        self.close_after_draft = true;
                        if !self.finish_close_after_save(attempt_id, window, cx) {
                            self.schedule_draft(window, cx);
                        }
                    }
                }
            }
            Ok(_) => {
                if close_attempt.is_some_and(|id| self.is_close_attempt_active(id)) {
                    self.cancel_pending_close(window, cx);
                }
                self.message = Some("The session did not confirm the save.".into());
            }
            Err(error) => {
                if close_attempt.is_some_and(|id| self.is_close_attempt_active(id)) {
                    self.cancel_pending_close(window, cx);
                }
                self.message = Some(explain(NotebookAction::Save, &error));
            }
        }
    }

    fn begin_close_attempt(&mut self) -> u64 {
        self.close_attempt_seq = self.close_attempt_seq.wrapping_add(1).max(1);
        let attempt_id = self.close_attempt_seq;
        self.active_close_attempt = Some(attempt_id);
        self.pending_close = true;
        attempt_id
    }

    pub(super) fn is_close_attempt_active(&self, attempt_id: u64) -> bool {
        self.pending_close && self.active_close_attempt == Some(attempt_id)
    }

    pub(crate) fn cancel_pending_close(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_pending_close_deferred(cx);
    }

    #[cfg(test)]
    pub(crate) fn arm_close_after_draft_for_test(&mut self) -> u64 {
        let attempt_id = self.begin_close_attempt();
        self.close_after_draft = true;
        attempt_id
    }

    #[cfg(test)]
    pub(crate) fn is_close_after_draft_for_test(&self) -> bool {
        self.close_after_draft || self.pending_close || self.active_close_attempt.is_some()
    }

    fn cancel_pending_close_deferred(&mut self, cx: &mut Context<Self>) {
        let was_readonly = std::mem::take(&mut self.close_editor_in_flight);
        self.pending_close = false;
        self.close_after_draft = false;
        self.active_close_attempt = None;
        self.close_attempt_seq = self.close_attempt_seq.wrapping_add(1);
        if was_readonly {
            cx.notify();
        }
        crate::cancel_quit(cx);
        if let Some(workspace) = self
            .workspace
            .as_ref()
            .and_then(gpui_kit::WeakEntity::upgrade)
        {
            cx.defer(move |cx| {
                workspace.update(cx, |workspace, _| workspace.cancel_closing_window());
            });
        }
    }

    pub(crate) fn cleanup_before_tab_replace(&mut self, window: &Window, cx: &mut App) {
        self.lsp.shutdown(cx);
        self.detach_agent_window(window, cx);
    }

    pub(crate) fn needs_close_confirmation(&self, cx: &App) -> bool {
        if self.closing
            || self.close_after_draft
            || self.close_editor_in_flight
            || self.publishing
            || !self.pending_replacements.is_empty()
            || self.needs_agent_close_confirmation(cx)
        {
            return true;
        }
        self.state.as_ref().is_some_and(|state| {
            CloseFacts::new(state, self.has_dirty_live_fields(cx), self.connected()).needs_prompt()
        })
    }

    fn finish_close_after_save(
        &mut self,
        attempt_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.close_after_draft || !self.is_close_attempt_active(attempt_id) {
            return false;
        }
        if self.has_live_uncommitted_editor_edits(window, cx) {
            self.cancel_pending_close(window, cx);
            return false;
        }
        if self.draft_saved.is_none() && !self.sending_draft {
            self.close_after_draft = false;
            self.finish_close(attempt_id, true, window, cx);
            true
        } else {
            false
        }
    }

    pub fn ask_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.closing || self.close_after_draft || self.close_editor_in_flight {
            return false;
        }
        if self.publishing || !self.pending_replacements.is_empty() {
            self.cancel_pending_close(window, cx);
            self.message = Some("The session is publishing the current cell.".into());
            cx.notify();
            return false;
        }
        self.closing = true;
        cx.defer_in(window, |this, window, cx| {
            this.closing = false;
            let entered = std::rc::Rc::new(std::cell::Cell::new(false));
            let entered_flag = entered.clone();
            this.check_agent_before_leaving(
                window,
                cx,
                Box::new(move |this, window, cx| {
                    entered_flag.set(true);
                    this.confirm_close(window, cx);
                }),
            );
            if !entered.get() && !this.closing {
                this.cancel_pending_close(window, cx);
            }
        });
        false
    }

    fn finish_close(
        &mut self,
        attempt_id: u64,
        require_clean_editors: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_close_attempt_active(attempt_id) {
            return;
        }
        if require_clean_editors && self.has_live_uncommitted_editor_edits(window, cx) {
            self.cancel_pending_close(window, cx);
            return;
        }
        let entered = std::rc::Rc::new(std::cell::Cell::new(false));
        let entered_flag = entered.clone();
        self.check_agent_before_leaving(
            window,
            cx,
            Box::new(move |this, window, cx| {
                entered_flag.set(true);
                if this.is_close_attempt_active(attempt_id) {
                    if require_clean_editors && this.has_live_uncommitted_editor_edits(window, cx) {
                        this.cancel_pending_close(window, cx);
                        return;
                    }
                    this.remove_window(window, cx);
                }
            }),
        );
        if !entered.get() && !self.closing && self.is_close_attempt_active(attempt_id) {
            self.cancel_pending_close(window, cx);
        }
    }

    fn remove_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_close = false;
        self.close_after_draft = false;
        self.active_close_attempt = None;
        self.close_editor_in_flight = false;
        self.lsp.shutdown(cx);
        self.detach_agent_window(window, cx);
        if let Some(workspace) = self
            .workspace
            .as_ref()
            .and_then(gpui_kit::WeakEntity::upgrade)
        {
            let entity = cx.entity();
            window.defer(cx, move |window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.finish_tab_closed(&entity, window, cx);
                });
            });
        } else {
            window.remove_window();
        }
    }

    fn confirm_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let has_draft = self.has_live_uncommitted_editor_edits(window, cx);
        let Some(state) = self.state.as_ref() else {
            self.remove_window(window, cx);
            return;
        };
        let facts = CloseFacts::new(state, has_draft, self.connected());
        if !facts.needs_prompt() {
            self.remove_window(window, cx);
            return;
        }
        self.closing = true;
        let choices = facts.choices();
        let labels: Vec<_> = choices.iter().map(|choice| choice.label()).collect();
        let answer = window.prompt(
            PromptLevel::Warning,
            "Close notebook?",
            Some(&facts.detail()),
            &labels,
            cx,
        );
        cx.spawn_in(window, async move |weak, cx| {
            let choice = answer.await.ok().and_then(|index| choices.get(index));
            let _ = weak.update_in(cx, |this, window, cx| {
                this.closing = false;
                let will_close =
                    matches!(choice, Some(CloseChoice::Save | CloseChoice::Close { .. }));
                let live_has_draft = this.has_live_uncommitted_editor_edits(window, cx);
                if will_close && let Some(state) = this.state.as_ref() {
                    let now = CloseFacts::new(state, live_has_draft, this.connected());
                    if now.unsaved && !facts.unsaved
                        || now.active && !facts.active
                        || now.queued > facts.queued
                        || now.disconnected && !facts.disconnected
                    {
                        this.confirm_close(window, cx);
                        return;
                    }
                }
                match choice {
                    Some(CloseChoice::Save) => this.save(false, true, window, cx),
                    Some(CloseChoice::Reconnect) => {
                        this.cancel_pending_close(window, cx);
                        this.connect(None, window, cx);
                    }
                    Some(CloseChoice::Close { discard }) => {
                        let discard = *discard;
                        let attempt_id = this.begin_close_attempt();
                        let entered = std::rc::Rc::new(std::cell::Cell::new(false));
                        let entered_flag = entered.clone();
                        this.check_agent_before_leaving(
                            window,
                            cx,
                            Box::new(move |this, window, cx| {
                                entered_flag.set(true);
                                this.close_editor(discard, attempt_id, window, cx);
                            }),
                        );
                        if !entered.get()
                            && !this.closing
                            && this.is_close_attempt_active(attempt_id)
                        {
                            this.cancel_pending_close(window, cx);
                        }
                    }
                    _ => {
                        this.cancel_pending_close(window, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn close_editor(
        &mut self,
        discard: bool,
        attempt_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_close_attempt_active(attempt_id) {
            return;
        }
        if !self.connected() {
            self.remove_window(window, cx);
            return;
        }
        // Make editors read-only while the irreversible server-side CloseEditor request is
        // in flight; cancel/error restores writability immediately.
        self.close_editor_in_flight = true;
        cx.notify();
        self.remote(
            move |client| request(&client, Request::CloseEditor { discard }),
            move |this, result, window, cx| {
                this.finish_close_editor_reply(attempt_id, result, window, cx);
            },
            window,
            cx,
        );
    }

    fn finish_close_editor_reply(
        &mut self,
        attempt_id: u64,
        result: Result<Reply>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_close_attempt_active(attempt_id) {
            let was_readonly = std::mem::take(&mut self.close_editor_in_flight);
            if matches!(result, Ok(Reply::Ok)) {
                // The server detached the old editor while this close attempt was cancelled
                // (e.g. due to subsequent typing); keep the notebook open with all drafts intact
                // and reconnect if the live handle was still attached.
                if self.connection.is_some() {
                    self.disconnect_session();
                    self.connect(None, window, cx);
                }
                self.message = Some(
                    "Close cancelled to preserve your edits; reconnecting to the session.".into(),
                );
            }
            if was_readonly || matches!(result, Ok(Reply::Ok)) {
                cx.notify();
            }
            return;
        }
        match result {
            Ok(Reply::Ok) => {
                self.close_editor_in_flight = false;
                self.finish_close(attempt_id, false, window, cx);
            }
            Ok(_) => {
                self.cancel_pending_close(window, cx);
                self.message = Some("The session did not confirm the close.".into());
            }
            Err(error) => {
                self.cancel_pending_close(window, cx);
                self.message = Some(explain(NotebookAction::Close, &error));
            }
        }
    }
}

fn set_document_title(path: Option<&Path>, window: &mut Window) {
    window.set_document_path(path);
    let title = path
        .and_then(Path::file_name)
        .map_or("Untitled".into(), |name| name.to_string_lossy());
    window.set_window_title(&format!("{title} — Turbobook"));
}

fn recovery_detail(unknown_runs: usize) -> String {
    let mut detail =
        String::from("Restore unsaved edits. Python starts with no queued runs or variables.");
    match unknown_runs {
        0 => {}
        1 => detail.push_str(" One previous run has an unknown outcome. Check its effects before running it again."),
        count => detail.push_str(&format!(" {count} previous runs have unknown outcomes. Check their effects before running them again.")),
    }
    detail
}

#[derive(Clone, Copy)]
struct CloseFacts {
    unsaved: bool,
    active: bool,
    queued: usize,
    disconnected: bool,
}

enum CloseChoice {
    Save,
    Close { discard: bool },
    Reconnect,
    Cancel,
}

impl CloseChoice {
    fn label(&self) -> &'static str {
        match self {
            Self::Save => "Save and Close",
            Self::Close { discard: true } => "Close Without Saving",
            Self::Close { discard: false } => "Close Notebook",
            Self::Reconnect => "Reconnect",
            Self::Cancel => "Keep Open",
        }
    }
}

impl CloseFacts {
    fn new(state: &Snapshot, local_draft: bool, connected: bool) -> Self {
        let last_editor = state.lifetime == Lifetime::Editor && state.editor_count <= 1;
        Self {
            unsaved: local_draft || last_editor && state.dirty(),
            active: connected && last_editor && state.active.is_some(),
            queued: if connected && last_editor {
                state.pending.len()
            } else {
                0
            },
            disconnected: !connected,
        }
    }

    fn needs_prompt(self) -> bool {
        self.unsaved || self.active || self.queued > 0 || self.disconnected
    }

    fn choices(self) -> &'static [CloseChoice] {
        use CloseChoice::{Cancel, Close, Reconnect, Save};
        match (self.unsaved, self.disconnected) {
            (true, true) => &[Reconnect, Close { discard: true }, Cancel],
            (true, false) => &[Save, Close { discard: true }, Cancel],
            (false, _) => &[Cancel, Close { discard: false }],
        }
    }

    fn detail(self) -> String {
        let mut facts = Vec::new();
        if self.unsaved {
            facts.push("This notebook has unsaved edits.".into());
        }
        if self.disconnected {
            facts.push("Python disconnected. Run status is unknown.".into());
            if self.unsaved {
                facts.push("Reconnect to save your edits before closing.".into());
            }
        }
        if self.active {
            facts.push("Closing stops the active run.".into());
        }
        match self.queued {
            0 => {}
            1 => facts.push("Closing cancels 1 queued run.".into()),
            count => facts.push(format!("Closing cancels {count} queued runs.")),
        }
        facts.join(" ")
    }
}

fn cell_language(kind: CellKind) -> &'static str {
    match kind {
        CellKind::Code => "python",
        CellKind::Markdown => "plaintext",
        CellKind::Sql => "sql",
    }
}

fn cell_placeholder(kind: CellKind) -> &'static str {
    match kind {
        CellKind::Code => "Write Python…",
        CellKind::Markdown => "Write Markdown…",
        CellKind::Sql => "Write SQL…",
    }
}

fn visual_line_count(input: &EditorState) -> usize {
    let map = input.display_map();
    if map.buffer_line_count() == input.text().lines_len() {
        map.display_row_count().max(1)
    } else {
        input.text().lines_len().max(1)
    }
}

fn composing(input: &Entity<EditorState>, window: &mut Window, cx: &mut App) -> bool {
    input.update(cx, |input, cx| {
        input.marked_text_range(window, cx).is_some()
    })
}

fn replace_source_checked(
    input: &Entity<EditorState>,
    source: &str,
    window: &mut Window,
    cx: &mut App,
) -> (usize, bool) {
    input.update(cx, |input, cx| {
        let cursor = input.cursor();
        let changed = input.text() != source;
        if changed {
            let selection = input.selected_range();
            let reversed = cursor == selection.start;
            let start = source.floor_char_boundary(selection.start.min(source.len()));
            let end = source.floor_char_boundary(selection.end.min(source.len()));
            input.replace_all(source.to_owned(), window, cx);
            input.set_selected_range_with_direction(start..end, reversed, cx);
        }
        (input.cursor(), changed)
    })
}

fn replace_source(
    input: &Entity<EditorState>,
    source: &str,
    window: &mut Window,
    cx: &mut App,
) -> usize {
    replace_source_checked(input, source, window, cx).0
}
fn editor_key(event: &KeyDownEvent) -> Option<KeyEvent> {
    let key = &event.keystroke;
    let modifiers = KeyModifiers::NONE
        | if key.modifiers.control {
            KeyModifiers::CONTROL
        } else {
            KeyModifiers::NONE
        }
        | if key.modifiers.alt {
            KeyModifiers::ALT
        } else {
            KeyModifiers::NONE
        }
        | if key.modifiers.shift {
            KeyModifiers::SHIFT
        } else {
            KeyModifiers::NONE
        };
    let code = match key.key.as_str() {
        "escape" => KeyCode::Esc,
        "enter" => KeyCode::Enter,
        "backspace" => KeyCode::Backspace,
        "delete" => KeyCode::Delete,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "tab" => KeyCode::Tab,
        "space" => KeyCode::Char(' '),
        value => {
            let mut chars = key.key_char.as_deref().unwrap_or(value).chars();
            let value = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            KeyCode::Char(value)
        }
    };
    Some(KeyEvent::new(code, modifiers))
}

#[cfg(test)]
pub(crate) fn split_source_at(source: &str, byte_offset: usize) -> (String, String) {
    let idx = source.floor_char_boundary(byte_offset.min(source.len()));
    let mut top = &source[..idx];
    let mut bottom = &source[idx..];
    if let Some(stripped) = top.strip_suffix('\n') {
        top = stripped;
    } else if let Some(stripped) = bottom.strip_prefix('\n') {
        bottom = stripped;
    }
    (top.to_owned(), bottom.to_owned())
}

#[cfg(test)]
pub(crate) fn merge_sources_pair(top: &str, bottom: &str) -> String {
    if top.is_empty() {
        bottom.to_owned()
    } else if bottom.is_empty() {
        top.to_owned()
    } else {
        format!("{top}\n{bottom}")
    }
}

struct ExportCellSpec {
    stored: StoredCell,
    output_range: Option<OutputRange>,
    inline_outputs: Vec<Output>,
}

struct ExportSpec {
    title: String,
    local_source: Option<PathBuf>,
    client: Option<Client>,
    cells: Vec<ExportCellSpec>,
}

const MANAGED_CELL_META_KEYS: &[&str] = &[
    "exec_count",
    "exec_ms",
    "turbobook_result_actor",
    "turbobook_result_revision",
    "turbobook_source_revision",
    "connection",
    "into",
    "collapsed",
    "output_collapsed",
];

fn hydrate_export_notebook(spec: ExportSpec, format: ExportFormat) -> Result<ExportNotebook> {
    let include_outputs = matches!(format, ExportFormat::Ipynb | ExportFormat::Html);
    if !include_outputs {
        return Ok(ExportNotebook {
            cells: spec.cells.into_iter().map(|cell| cell.stored).collect(),
            ..ExportNotebook::default()
        });
    }
    let mut notebook = ExportNotebook::default();
    let mut disk_cells: HashMap<String, StoredCell> = HashMap::new();
    if let Some(src) = spec.local_source.as_deref()
        && let Ok((disk, _)) = turbobook::storage::read_notebook(src)
    {
        notebook.metadata = disk.metadata;
        notebook.extra = disk.extra;
        for cell in disk.cells {
            disk_cells.insert(cell.id.clone(), cell);
        }
    }
    let mut hydrated_cells = Vec::with_capacity(spec.cells.len());
    for mut cell_spec in spec.cells {
        let disk_match = disk_cells.remove(&cell_spec.stored.id);
        if let Some(ref disk_cell) = disk_match {
            for (k, v) in &disk_cell.meta {
                if MANAGED_CELL_META_KEYS.contains(&k.as_str()) {
                    continue;
                }
                if k == "ipynb"
                    && let Some(disk_ipynb) = v.as_object()
                {
                    let unmanaged_ipynb: serde_json::Map<String, serde_json::Value> = disk_ipynb
                        .iter()
                        .filter(|(key, _)| key.as_str() != "cellView")
                        .map(|(key, val)| (key.clone(), val.clone()))
                        .collect();
                    if !unmanaged_ipynb.is_empty() {
                        let target = cell_spec
                            .stored
                            .meta
                            .entry("ipynb".to_owned())
                            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
                        if let Some(obj) = target.as_object_mut() {
                            for (key, val) in unmanaged_ipynb {
                                obj.entry(key).or_insert(val);
                            }
                        }
                    }
                    continue;
                }
                cell_spec
                    .stored
                    .meta
                    .entry(k.clone())
                    .or_insert_with(|| v.clone());
            }
            for (k, v) in &disk_cell.extra {
                cell_spec
                    .stored
                    .extra
                    .entry(k.clone())
                    .or_insert_with(|| v.clone());
            }
        }
        let outputs = match cell_spec.output_range.as_ref() {
            // An authoritative session output count of 0 means outputs were cleared:
            // never fall back to stale disk outputs.
            Some(range) if range.count == 0 => Vec::new(),
            Some(range) => {
                if let Some(client) = spec.client.as_ref() {
                    let mut fetched = Vec::with_capacity(range.count);
                    for index in 0..range.count {
                        fetched.push(client.fetch_output(range, index)?);
                    }
                    fetched
                } else if !cell_spec.inline_outputs.is_empty() {
                    cell_spec.inline_outputs
                } else {
                    bail!(
                        "Cannot export full cell outputs while disconnected from Python. Reconnect to the session and try exporting again."
                    );
                }
            }
            None => cell_spec.inline_outputs,
        };
        cell_spec.stored.outputs = outputs;
        hydrated_cells.push(cell_spec.stored);
    }
    notebook.cells = hydrated_cells;
    Ok(notebook)
}

fn write_export_file(dest: &Path, format: ExportFormat, spec: ExportSpec) -> Result<()> {
    let title = spec.title.clone();
    let notebook = hydrate_export_notebook(spec, format)?;
    match format {
        ExportFormat::Ipynb => {
            let bytes = turbobook::ipynb::build_ipynb_bytes(&notebook)?;
            turbobook::write_atomic(dest, &bytes)?;
        }
        ExportFormat::Py => {
            let text = export_cells_py(&notebook.cells);
            turbobook::write_atomic(dest, text.as_bytes())?;
        }
        ExportFormat::Md => {
            let text = export_cells_md(&notebook.cells);
            turbobook::write_atomic(dest, text.as_bytes())?;
        }
        ExportFormat::Html => {
            let text = export_cells_html(&title, &notebook.cells);
            turbobook::write_atomic(dest, text.as_bytes())?;
        }
    }
    Ok(())
}

pub(crate) fn export_cells_py(cells: &[StoredCell]) -> String {
    let mut out = String::new();
    for (idx, StoredCell { kind, source, .. }) in cells.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        match kind {
            CellKind::Code => {
                out.push_str("# %%\n");
                out.push_str(source);
                if !source.ends_with('\n') {
                    out.push('\n');
                }
            }
            CellKind::Markdown => {
                out.push_str("# %% [markdown]\n");
                for line in source.lines() {
                    if line.is_empty() {
                        out.push_str("#\n");
                    } else {
                        out.push_str("# ");
                        out.push_str(line);
                        out.push('\n');
                    }
                }
            }
            CellKind::Sql => {
                out.push_str("# %% [sql]\n");
                for line in source.lines() {
                    if line.is_empty() {
                        out.push_str("#\n");
                    } else {
                        out.push_str("# ");
                        out.push_str(line);
                        out.push('\n');
                    }
                }
            }
        }
    }
    out
}

pub(crate) fn export_cells_md(cells: &[StoredCell]) -> String {
    let mut out = String::new();
    for (idx, StoredCell { kind, source, .. }) in cells.iter().enumerate() {
        if idx > 0 {
            out.push_str("\n\n");
        }
        match kind {
            CellKind::Markdown => out.push_str(source.trim_end()),
            CellKind::Code => {
                out.push_str("```python\n");
                out.push_str(source.trim_end());
                out.push_str("\n```");
            }
            CellKind::Sql => {
                out.push_str("```sql\n");
                out.push_str(source.trim_end());
                out.push_str("\n```");
            }
        }
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn render_inline_markdown_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix('`')
            && let Some(end) = after.find('`')
        {
            out.push_str("<code>");
            out.push_str(&escape_html(&after[..end]));
            out.push_str("</code>");
            rest = &after[end + 1..];
            continue;
        }
        if let Some(after) = rest.strip_prefix("**")
            && let Some(end) = after.find("**")
            && end > 0
        {
            out.push_str("<strong>");
            out.push_str(&render_inline_markdown_html(&after[..end]));
            out.push_str("</strong>");
            rest = &after[end + 2..];
            continue;
        }
        if let Some(after) = rest.strip_prefix('*')
            && !after.starts_with('*')
            && let Some(end) = after.find('*')
            && end > 0
        {
            out.push_str("<em>");
            out.push_str(&render_inline_markdown_html(&after[..end]));
            out.push_str("</em>");
            rest = &after[end + 1..];
            continue;
        }
        if let Some(after) = rest.strip_prefix('[')
            && let Some(mid) = after.find("](")
            && let Some(close) = after[mid + 2..].find(')')
        {
            let label = &after[..mid];
            let url = after[mid + 2..mid + 2 + close].trim();
            let is_external_http = url.starts_with("https://") || url.starts_with("http://");
            let safe_url = !url.chars().any(char::is_control)
                && !url.contains('\\')
                && !url.starts_with("//")
                && (is_external_http
                    || url.starts_with("mailto:")
                    || url.starts_with('#')
                    || (!url.is_empty() && !url.contains(':')));
            if safe_url {
                out.push_str("<a href=\"");
                out.push_str(&escape_html(url));
                if is_external_http {
                    out.push_str("\" target=\"_blank\" rel=\"noopener noreferrer\">");
                } else {
                    out.push_str("\" rel=\"noopener noreferrer\">");
                }
                out.push_str(&escape_html(label));
                out.push_str("</a>");
                rest = &after[mid + 2 + close + 1..];
                continue;
            }
        }
        let ch = rest.chars().next().unwrap();
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
        rest = &rest[ch.len_utf8()..];
    }
    out
}

fn render_markdown_html(source: &str) -> String {
    let mut out = String::new();
    let lines: Vec<&str> = source.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        if let Some(fence_rest) = trimmed.strip_prefix("```") {
            let lang = fence_rest.trim();
            i += 1;
            let mut code = String::new();
            while i < lines.len() && !lines[i].trim().starts_with("```") {
                if !code.is_empty() {
                    code.push('\n');
                }
                code.push_str(lines[i]);
                i += 1;
            }
            if i < lines.len() {
                i += 1;
            }
            if lang.is_empty() {
                out.push_str("<pre><code>");
            } else {
                out.push_str("<pre><code class=\"language-");
                out.push_str(&escape_html(lang));
                out.push_str("\">");
            }
            out.push_str(&escape_html(&code));
            out.push_str("</code></pre>\n");
            continue;
        }
        if matches!(trimmed, "---" | "***" | "___") {
            out.push_str("<hr>\n");
            i += 1;
            continue;
        }
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
            let text = trimmed[hashes + 1..].trim();
            out.push_str(&format!(
                "<h{hashes}>{}</h{hashes}>\n",
                render_inline_markdown_html(text)
            ));
            i += 1;
            continue;
        }
        if trimmed.starts_with("> ") || trimmed == ">" {
            out.push_str("<blockquote><p>");
            let mut first = true;
            while i < lines.len() {
                let t = lines[i].trim();
                let Some(content) = t.strip_prefix("> ").or_else(|| (t == ">").then_some(""))
                else {
                    break;
                };
                if !first {
                    out.push_str("<br>");
                }
                out.push_str(&render_inline_markdown_html(content));
                first = false;
                i += 1;
            }
            out.push_str("</p></blockquote>\n");
            continue;
        }
        if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
            out.push_str("<ul>\n");
            while i < lines.len() {
                let t = lines[i].trim();
                let Some(item) = t
                    .strip_prefix("- ")
                    .or_else(|| t.strip_prefix("* "))
                    .or_else(|| t.strip_prefix("+ "))
                else {
                    break;
                };
                out.push_str("<li>");
                out.push_str(&render_inline_markdown_html(item));
                out.push_str("</li>\n");
                i += 1;
            }
            out.push_str("</ul>\n");
            continue;
        }
        fn ordered_item(s: &str) -> Option<&str> {
            let digits = s.bytes().take_while(|b| b.is_ascii_digit()).count();
            if digits > 0 && s[digits..].starts_with(". ") {
                Some(&s[digits + 2..])
            } else {
                None
            }
        }
        if ordered_item(trimmed).is_some() {
            out.push_str("<ol>\n");
            while i < lines.len() {
                let Some(item) = ordered_item(lines[i].trim()) else {
                    break;
                };
                out.push_str("<li>");
                out.push_str(&render_inline_markdown_html(item));
                out.push_str("</li>\n");
                i += 1;
            }
            out.push_str("</ol>\n");
            continue;
        }
        out.push_str("<p>");
        let mut first = true;
        while i < lines.len() {
            let t = lines[i].trim();
            if t.is_empty()
                || t.starts_with("```")
                || t.starts_with("> ")
                || t.starts_with("- ")
                || t.starts_with("* ")
                || t.starts_with("+ ")
                || ordered_item(t).is_some()
                || matches!(t, "---" | "***" | "___")
                || {
                    let h = t.bytes().take_while(|&b| b == b'#').count();
                    (1..=6).contains(&h) && t.as_bytes().get(h) == Some(&b' ')
                }
            {
                break;
            }
            if !first {
                out.push_str("<br>");
            }
            out.push_str(&render_inline_markdown_html(t));
            first = false;
            i += 1;
        }
        out.push_str("</p>\n");
    }
    out
}

fn render_output_html(output: &Output) -> String {
    if let Some(widget_json) = output.data.get("application/vnd.turbobook.widget+json")
        && let Some(spec) = crate::widgets::WidgetSpec::parse(widget_json)
    {
        return format!(
            "<div class=\"out widget\">{}</div>\n",
            escape_html(&spec.plain_summary())
        );
    }
    if let Some(table_json) = output.data.get("application/vnd.turbobook.table+json")
        && let Some(preview) = crate::output::Preview::parse(table_json)
    {
        let mut html = String::from("<div class=\"out table-wrap\"><table><thead><tr>");
        for col in &preview.columns {
            html.push_str("<th>");
            html.push_str(&escape_html(&col.name));
            html.push_str("</th>");
        }
        html.push_str("</tr></thead><tbody>");
        for (row_ix, row) in preview.rows.iter().enumerate() {
            html.push_str("<tr>");
            for (col_ix, cell) in row.iter().enumerate() {
                let shown = preview
                    .columns
                    .get(col_ix)
                    .map(|c| c.display(row_ix, cell))
                    .unwrap_or_else(|| cell.clone());
                html.push_str("<td>");
                html.push_str(&escape_html(shown.as_ref()));
                html.push_str("</td>");
            }
            html.push_str("</tr>");
        }
        html.push_str("</tbody></table>");
        let caption = preview.caption();
        if !caption.is_empty() {
            html.push_str("<div class=\"out-caption\">");
            html.push_str(&escape_html(&caption));
            html.push_str("</div>");
        }
        html.push_str("</div>\n");
        return html;
    }
    if let Some(png_b64) = output.data.get("image/png") {
        let cleaned: String = png_b64
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        if !cleaned.is_empty() {
            return format!(
                "<div class=\"out image\"><img src=\"data:image/png;base64,{}\" alt=\"Cell output image\"></div>\n",
                escape_html(&cleaned)
            );
        }
    }
    if let Some(svg) = output.data.get("image/svg+xml")
        && !svg.trim().is_empty()
    {
        let encoded = BASE64_STANDARD.encode(svg.as_bytes());
        return format!(
            "<div class=\"out image\"><img src=\"data:image/svg+xml;base64,{encoded}\" alt=\"Cell output SVG\"></div>\n"
        );
    }
    if let Some(md) = output.data.get("text/markdown")
        && !md.trim().is_empty()
    {
        return format!("<div class=\"out md\">{}</div>\n", render_markdown_html(md));
    }
    if let Some(latex) = output.data.get("text/latex")
        && !latex.trim().is_empty()
    {
        return format!("<pre class=\"out latex\">{}</pre>\n", escape_html(latex));
    }
    if let Some(json_str) = output.data.get("application/json") {
        let pretty = serde_json::from_str::<serde_json::Value>(json_str)
            .ok()
            .and_then(|v| serde_json::to_string_pretty(&v).ok())
            .unwrap_or_else(|| json_str.clone());
        return format!("<pre class=\"out json\">{}</pre>\n", escape_html(&pretty));
    }
    if output.kind == "error" || !output.traceback.is_empty() || output.ename.is_some() {
        let text = if !output.traceback.is_empty() {
            crate::output::strip_ansi(&output.traceback.concat())
        } else if let (Some(name), Some(val)) = (&output.ename, &output.evalue) {
            format!("{name}: {val}")
        } else {
            output
                .ename
                .clone()
                .or_else(|| output.text.clone())
                .unwrap_or_else(|| "Error".into())
        };
        return format!("<pre class=\"out error\">{}</pre>\n", escape_html(&text));
    }
    let text = output
        .text
        .as_deref()
        .or_else(|| output.data.get("text/plain").map(String::as_str))
        .unwrap_or_default();
    if text.is_empty() {
        return String::new();
    }
    let clean = crate::output::strip_ansi(text);
    let class = match (output.kind.as_str(), output.name.as_deref()) {
        ("stderr", _) | ("stream", Some("stderr")) => "out stream stderr",
        ("stdout", _) | ("stream", Some("stdout")) => "out stream stdout",
        _ => "out text",
    };
    format!("<pre class=\"{class}\">{}</pre>\n", escape_html(&clean))
}

pub(crate) fn export_cells_html(title: &str, cells: &[StoredCell]) -> String {
    let mut body = String::new();
    for cell in cells {
        match cell.kind {
            CellKind::Markdown => {
                body.push_str("<section class=\"cell md\"><div class=\"md-body\">\n");
                body.push_str(&render_markdown_html(&cell.source));
                body.push_str("</div></section>\n");
            }
            CellKind::Code | CellKind::Sql => {
                let is_sql = cell.kind == CellKind::Sql;
                let class = if is_sql { "cell code sql" } else { "cell code" };
                body.push_str(&format!("<section class=\"{class}\">"));
                let mut meta_parts = Vec::new();
                if let Some(count) = cell.exec_count() {
                    meta_parts.push(format!("[{count}]"));
                }
                if is_sql {
                    meta_parts.push("SQL".into());
                    if let Some(conn) = cell.sql_connection() {
                        meta_parts.push(format!("connection: {conn}"));
                    }
                    if let Some(into) = cell.sql_into() {
                        meta_parts.push(format!("into: {into}"));
                    }
                }
                if !meta_parts.is_empty() {
                    body.push_str("<div class=\"cell-meta\">");
                    body.push_str(&escape_html(&meta_parts.join(" · ")));
                    body.push_str("</div>");
                }
                body.push_str("<pre class=\"source\"><code>");
                body.push_str(&escape_html(&cell.source));
                body.push_str("</code></pre>");
                if !cell.outputs.is_empty() {
                    let is_stale_output = cell
                        .result_revision()
                        .is_some_and(|res_rev| res_rev != cell.source_revision());
                    let mut rendered_outputs = String::new();
                    for out in &cell.outputs {
                        rendered_outputs.push_str(&render_output_html(out));
                    }
                    if !rendered_outputs.is_empty() {
                        if is_stale_output {
                            body.push_str("<div class=\"outputs stale\">\n");
                            body.push_str("<div class=\"stale-warning\" role=\"note\">Stale output: cell source was edited after this output was produced.</div>\n");
                        } else {
                            body.push_str("<div class=\"outputs\">\n");
                        }
                        body.push_str(&rendered_outputs);
                        body.push_str("</div>");
                    }
                }
                body.push_str("</section>\n");
            }
        }
    }
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; img-src data:;\">\n<title>{}</title>\n<style>body{{font-family:-apple-system,system-ui,sans-serif;max-width:900px;margin:2rem auto;padding:0 1.5rem;color:#1f1f22;background:#fff;line-height:1.55}}.cell{{margin:0 0 14px;border:1px solid rgba(0,0,0,.1);border-radius:0}}.cell-meta{{padding:6px 12px;font:11px/1.3 ui-monospace,SFMono-Regular,Menlo,monospace;color:#666;border-bottom:1px solid rgba(0,0,0,.08);background:#f2f2f4}}pre{{margin:0;padding:12px;overflow:auto;font:13px/1.5 ui-monospace,SFMono-Regular,Menlo,monospace}}.cell.code>.source{{background:#f7f7f8}}.md-body{{padding:12px 16px}}.md-body h1,.md-body h2,.md-body h3{{margin:.6em 0 .35em}}.md-body p{{margin:.45em 0}}.md-body code{{background:#f2f2f4;padding:1px 4px;font:12.5px ui-monospace,SFMono-Regular,Menlo,monospace}}.md-body pre{{background:#f7f7f8;border:1px solid rgba(0,0,0,.08);margin:.5em 0}}.md-body blockquote{{margin:.5em 0;padding-left:12px;border-left:3px solid rgba(0,0,0,.18);color:#555}}.outputs{{border-top:1px solid rgba(0,0,0,.08);background:#fff}}.stale-warning{{padding:6px 12px;font:11.5px/1.35 -apple-system,system-ui,sans-serif;color:#8a4b00;background:#fff8e6;border-bottom:1px solid rgba(138,75,0,.18)}}.out{{padding:10px 12px;border-top:1px solid rgba(0,0,0,.05)}}.out:first-child{{border-top:none}}.out.stderr{{color:#8a4b00;background:#fffaf0}}.out.error{{color:#a81c1c;background:#fff5f5}}.out.image img{{max-width:100%;height:auto;display:block}}.out.table-wrap{{overflow:auto}}.out.table-wrap table{{border-collapse:collapse;font:12px/1.4 ui-monospace,SFMono-Regular,Menlo,monospace;width:100%}}.out.table-wrap th,.out.table-wrap td{{border:1px solid rgba(0,0,0,.1);padding:4px 8px;text-align:left}}.out.table-wrap th{{background:#f5f5f7}}.out-caption{{font-size:11px;color:#666;margin-top:6px}}.out.widget{{font-size:12.5px;color:#333;background:#f9f9fb}}</style>\n</head>\n<body>\n{body}</body>\n</html>\n",
        escape_html(title)
    )
}

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
mod m5_m8_tests {
    use super::*;
    use gpui_kit::TestAppContext;
    use std::{cell::Cell as Counter, rc::Rc};

    #[gpui_kit::test]
    fn streaming_burst_into_capped_transcript_skips_notebook_notify(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.add_window(|w, cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.receive(tests::state(1, "x = 1"), w, cx);
            book.enter_now("cell", true, false, w, cx);
            book
        });
        cx.run_until_parked();

        let owner = OutputOwner::Run { id: "run-1".into() };
        let token_1 = Arc::new(());
        window
            .update(cx, |book, w, cx| {
                let entry = book.outputs.entry(owner.clone()).or_default();
                entry.pending = Some(token_1.clone());
                let initial = (0..15).map(|i| format!("line {i}\n")).collect::<String>();
                book.complete_output(
                    &owner,
                    &token_1,
                    Ok(vec![PresentedOutput::Stream(
                        StreamChannel::Stdout,
                        initial.into(),
                    )]),
                    w,
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();

        let notify_count = Rc::new(Counter::new(0));
        let _obs = window
            .update(cx, |_, _, cx| {
                let count = notify_count.clone();
                let entity = cx.entity();
                App::observe(cx, &entity, move |_, _| count.set(count.get() + 1))
            })
            .unwrap();

        let token_2 = Arc::new(());
        window
            .update(cx, |book, w, cx| {
                let entry = book.outputs.get_mut(&owner).unwrap();
                entry.pending = Some(token_2.clone());
                book.complete_output(
                    &owner,
                    &token_2,
                    Ok(vec![PresentedOutput::Stream(
                        StreamChannel::Stdout,
                        "burst line 16\nburst line 17\n".into(),
                    )]),
                    w,
                    cx,
                );
            })
            .unwrap();

        assert_eq!(
            notify_count.get(),
            0,
            "streaming burst into an already-capped TranscriptPane must not invalidate Notebook"
        );
        window
            .update(cx, |book, _, _| {
                let copied = book
                    .copy_cell_output_text(&OutputRange {
                        owner: owner.clone(),
                        count: 2,
                    })
                    .unwrap();
                assert!(copied.contains("burst line 17"));
            })
            .unwrap();
    }
}
