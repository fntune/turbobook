use crate::connection::explain;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use turbobook::feedback::Action as NotebookAction;

use anyhow::{Result, bail};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use gpui_kit::{
    App, AppContext as _, Context, Entity, EntityInputHandler as _, FocusHandle, Focusable as _,
    KeyDownEvent, ListAlignment, ListOffset, ListState, PromptLevel, Subscription, Task, Window,
    base::input::{Enter, Rope, RopeExt as _},
    component::input::{EditorState, InputEvent},
    px,
};
use turbobook::{
    client::Client,
    editor::{Editor, Mode, merge_sources},
    protocol::{
        AcceptedCell, ActorKind, Cell, CellChange, CellKind, CellSubmission, Draft, Lifetime,
        OutputOwner, OutputRange, Projection, Reply, Request, Run, RunChange, RunState,
        SessionChange, Snapshot, StreamFrame,
    },
};

use crate::{
    appearance::PaneTab,
    connection::{Connection, request},
    output::{PresentedOutput, StreamChannel},
    preferences::EditingMode,
    transcript::Transcript,
};

mod agents;

pub(crate) const EMPTY_CELL: &str = "";

pub(crate) struct Field {
    pub input: Entity<EditorState>,
    pub lines: usize,
    base: Arc<str>,
    revision: Option<u64>,
    pub conflict: Option<Conflict>,
    _subscription: Subscription,
}

impl Field {
    fn dirty(&self, id: &str, cx: &App) -> bool {
        (!id.is_empty() && self.revision.is_none())
            || self.input.read(cx).text() != self.base.as_ref()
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
    received: usize,
    requested: usize,
    error: Option<String>,
}

impl LoadedOutput {
    fn append(&mut self, outputs: Vec<PresentedOutput>, owner: &OutputOwner, cx: &mut App) {
        self.received += outputs.len();
        let mut outputs = outputs.into_iter().peekable();
        while let Some(output) = outputs.next() {
            let PresentedOutput::Stream(channel, text) = output else {
                self.values.push(OutputItem::Result(Arc::new(output)));
                continue;
            };
            let view = match self.values.last() {
                Some(OutputItem::Stream(previous, view)) if *previous == channel => view.clone(),
                _ => {
                    let view =
                        cx.new(|_| Transcript::new(matches!(owner, OutputOwner::Run { .. })));
                    self.values.push(OutputItem::Stream(channel, view.clone()));
                    view
                }
            };
            view.update(cx, |transcript, cx| {
                let rest = std::iter::from_fn(|| {
                    match outputs.next_if(|output| matches!(output, PresentedOutput::Stream(next, _) if *next == channel)) {
                        Some(PresentedOutput::Stream(_, text)) => Some(text),
                        _ => None,
                    }
                });
                transcript.extend(std::iter::once(text).chain(rest), cx);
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

pub(crate) struct Notebook {
    #[cfg(target_os = "macos")]
    input_presentation: crate::presentation::InputPresentation,
    connection: Option<Connection>,
    generation: u64,
    pub state: Option<Snapshot>,
    pub runs: HashMap<String, RunView>,
    pub scratch_count: usize,
    pub activity_rows: VecDeque<String>,
    pub activity_scroll: ListState,
    pub runs_by_cell: HashMap<String, CellRuns>,
    pub cell_outputs: HashMap<String, OutputRange>,
    pub fields: HashMap<String, Field>,
    pub active: String,
    pub path: Option<PathBuf>,
    pub message: Option<String>,
    saved_notice: Option<(String, Task<()>)>,
    pub connecting: bool,
    pub activity: bool,
    pub shell: crate::appearance::Shell,
    pub content_view: Option<Entity<crate::view::NotebookContent>>,
    agents: agents::AgentPanel,
    pub scroll: ListState,
    pub rows: Vec<String>,
    positions: HashMap<String, usize>,
    row_focus: HashMap<String, FocusHandle>,
    pub focus: FocusHandle,
    pub editor: Editor,
    pub editing_mode: EditingMode,
    outputs: HashMap<OutputOwner, LoadedOutput>,
    pending_draft: Option<LocalDraft>,
    draft_saved: Option<LocalDraft>,
    draft_timer: Option<Task<()>>,
    sending_draft: bool,
    stream_task: Option<Task<()>>,
    publishing: bool,
    after_publish: Option<PublishedAction>,
    closing: bool,
    close_after_draft: bool,
    recovering: bool,
}

impl Notebook {
    pub fn new(path: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            weak.update(cx, |this, cx| this.ask_close(window, cx))
                .unwrap_or(true)
        });
        set_document_title(path.as_deref(), window);
        let mut this = Self::unconnected(path, cx);
        this.connect(None, window, cx);
        this
    }

    pub(crate) fn unconnected(path: Option<PathBuf>, cx: &mut Context<Self>) -> Self {
        Self {
            connection: None,
            generation: 0,
            state: None,
            runs: HashMap::new(),
            scratch_count: 0,
            activity_rows: VecDeque::new(),
            activity_scroll: ListState::new(0, ListAlignment::Top, px(150.)),
            runs_by_cell: HashMap::new(),
            cell_outputs: HashMap::new(),
            fields: HashMap::new(),
            active: EMPTY_CELL.into(),
            path,
            message: None,
            saved_notice: None,
            connecting: false,
            activity: false,
            shell: Default::default(),
            content_view: None,
            agents: Default::default(),
            scroll: ListState::new(0, ListAlignment::Top, px(260.)),
            rows: Vec::new(),
            positions: HashMap::new(),
            row_focus: HashMap::new(),
            focus: cx.focus_handle(),
            editor: Editor::new("", true),
            editing_mode: EditingMode::current(cx),
            outputs: HashMap::new(),
            pending_draft: None,
            draft_saved: None,
            #[cfg(target_os = "macos")]
            input_presentation: Default::default(),
            draft_timer: None,
            sending_draft: false,
            stream_task: None,
            publishing: false,
            after_publish: None,
            closing: false,
            close_after_draft: false,
            recovering: false,
        }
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
        cx.notify();
        let connection = cx
            .background_spawn(async move { Connection::open(path.as_deref(), python.as_deref()) });
        cx.spawn_in(window, async move |weak, cx| {
            let outcome = connection.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                match outcome {
                    Ok((connection, frames)) => {
                        this.generation += 1;
                        this.connection = Some(connection);
                        this.draft_saved = None;
                        this.subscribe(frames, window, cx);
                    }
                    Err(error) => {
                        this.connecting = false;
                        this.message = Some(explain(NotebookAction::Connect, &error));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn subscribe(
        &mut self,
        frames: async_channel::Receiver<Result<StreamFrame>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let executor = cx.background_executor().clone();
        self.stream_task = Some(cx.spawn_in(window, async move |weak, cx| {
            while let Ok(first) = frames.recv().await {
                let Ok(interval) = weak.update_in(cx, |_, window, cx| {
                    window
                        .refresh_interval(cx)
                        .unwrap_or(Duration::from_millis(16))
                }) else {
                    break;
                };
                executor.timer(interval).await;
                let Ok(keep) = weak.update_in(cx, |this, window, cx| {
                    let mut changed = false;
                    for frame in std::iter::once(first)
                        .chain(std::iter::from_fn(|| frames.try_recv().ok()).take(63))
                    {
                        let Some(redraw) = this.stream_frame(frame, window, cx) else {
                            cx.notify();
                            return false;
                        };
                        changed |= redraw;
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

    fn stream_frame(
        &mut self,
        frame: Result<StreamFrame>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<bool> {
        match frame {
            Ok(StreamFrame::Projection(projection)) => {
                self.project(*projection, window, cx);
                Some(true)
            }
            Ok(StreamFrame::Change(change)) => Some(self.apply(*change, window, cx)),
            Ok(StreamFrame::Resumed(_)) => Some(false),
            Err(error) => {
                self.connection.take();
                self.generation += 1;
                self.sending_draft = false;
                self.close_after_draft = false;
                self.recovering = false;
                self.draft_timer.take();
                self.connecting = false;
                self.reset_publish();
                self.message = Some(explain(NotebookAction::Connect, &error));
                None
            }
        }
    }

    fn project(&mut self, projection: Projection, window: &mut Window, cx: &mut Context<Self>) {
        let first = self.state.is_none();
        let new_session = self
            .state
            .as_ref()
            .is_none_or(|old| old.id != projection.cursor.session);
        self.connecting = false;
        self.runs.clear();
        self.scratch_count = 0;
        self.activity_rows.clear();
        self.runs_by_cell.clear();
        self.cell_outputs.clear();
        self.outputs.clear();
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
        self.receive(
            projection.state.into_snapshot(&projection.cursor, cells),
            window,
            cx,
        );
        self.note_draft(window, cx);
        self.load_edit_index(new_session, window, cx);
        if first {
            let id = self
                .state
                .as_ref()
                .and_then(|state| state.cells.first())
                .map_or_else(String::new, |cell| cell.id.clone());
            self.enter_now(&id, id.is_empty(), false, window, cx);
        }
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
    }

    fn apply(
        &mut self,
        change: SessionChange,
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
        let mut redraw = change.edit.is_some() || change.cell.is_some();
        if let Some(edit) = change.edit {
            self.record_edit(edit);
        }
        let mut topology_changed = false;
        let mut source_changed = false;
        let mut changed_rows = HashSet::new();
        let mut output_changed = None;
        if let Some(cell) = change.cell {
            match cell {
                CellChange::Upsert { index, cell } => {
                    let id = cell.id.clone();
                    let replaced = self.cell_outputs.insert(id.clone(), cell.outputs.clone());
                    if let Some(old) = replaced
                        && old.owner != cell.outputs.owner
                    {
                        self.outputs.remove(&old.owner);
                    }
                    let cell = cell.into_cell(Vec::new());
                    self.sync_field(&cell, window, cx);
                    if let Some(current) = state.cells.get_mut(index).filter(|old| old.id == id) {
                        source_changed = current.revision != cell.revision;
                        *current = cell;
                        changed_rows.insert(id);
                    } else {
                        state.cells.insert(index.min(state.cells.len()), cell);
                        topology_changed = true;
                    }
                }
                CellChange::Delete { id } => {
                    if let Some(output) = self.cell_outputs.remove(&id) {
                        self.outputs.remove(&output.owner);
                    }
                    if let Some(index) = self.positions.get(&id).copied()
                        && state.cells.get(index).is_some_and(|cell| cell.id == id)
                    {
                        state.cells.remove(index);
                        self.retain_deleted_field(&id, cx);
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
                    self.upsert_run(run, true);
                }
                RunChange::Output { id, outputs } => {
                    if let Some(view) = self.runs.get_mut(&id) {
                        view.outputs = outputs;
                        output_changed = Some(id);
                    }
                }
            }
        }
        if let Some(meta) = change.state {
            // Session Details, save and close read the current snapshot when invoked.
            // Only changes displayed in the notebook need a render here.
            redraw |= state.path != meta.path
                || (!self.has_draft() && state.dirty() != (meta.revision != meta.saved_revision))
                || state.active != meta.active
                || state.pending != meta.pending
                || state.pause != meta.pause
                || state.unknown_runs != meta.unknown_runs
                || state.recovery_available != meta.recovery_available
                || state.recovered_drafts.len() != meta.recovered_drafts.len();
            if state.pause != meta.pause {
                for pause in state.pause.iter().chain(&meta.pause) {
                    if let Some(run) = self.runs.get(&pause.run) {
                        changed_rows.extend(run.run.cell.clone());
                    }
                }
            }
            state = meta.into_snapshot(&change.cursor, state.cells);
        } else {
            state.event = change.cursor.sequence;
        }
        let path_changed = self.path != state.path;
        if path_changed {
            self.set_state(state, window, cx);
            if self.uses_agent_project() {
                self.bind_project(window, cx);
            }
        } else {
            self.state = Some(state);
        }
        if topology_changed {
            self.reconcile_rows(cx);
        }
        if source_changed || topology_changed || path_changed {
            self.agent_sources_changed(cx);
        }
        if let Some(id) = output_changed
            && !self.hydrate_visible_stream(&id, window, cx)
        {
            let run = &self.runs[&id].run;
            redraw |= run.cell.is_some() || self.activity || self.reviewing_run(&id, window);
            changed_rows.extend(run.cell.clone());
            self.remeasure_activity(&id);
        }
        for id in changed_rows {
            self.remeasure(&id);
        }
        self.finish_agent_navigation(window, cx);
        self.finish_published(window, cx);
        redraw
    }

    fn upsert_run(&mut self, run: RunState, update_activity_scroll: bool) {
        let id = run.id.clone();
        let previous = self.runs.get(&id).map(|view| &view.run);
        let waiting = !run.started && run.outcome.is_none();
        let previously_waiting = previous.is_some_and(|run| !run.started && run.outcome.is_none());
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
                index.latest = Some(id.clone());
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
        self.hydrate_output(range, window, cx);
        let entry = &self.outputs[&range.owner];
        OutputView {
            values: entry.values.clone(),
            loading: entry.error.is_none() && entry.received == 0 && range.count != 0,
            error: entry.error.clone(),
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
        (shown_in_activity || shown_in_cell || self.reviewing_run(id, window)).then_some(range)
    }

    fn hydrate_output(&mut self, range: &OutputRange, window: &Window, cx: &mut Context<Self>) {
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
                        client
                            .fetch_output(&output_range, index)
                            .map(PresentedOutput::prepare)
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

    fn complete_output(
        &mut self,
        owner: &OutputOwner,
        token: &Arc<()>,
        result: Result<Vec<PresentedOutput>>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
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
        match result {
            Ok(outputs) => {
                entry.append(outputs, owner, cx);
                entry.error = None;
            }
            Err(error) => entry.error = Some(explain(NotebookAction::ReadOutput, &error)),
        }
        match owner {
            OutputOwner::Cell { id, .. } => self.remeasure(id),
            OutputOwner::Run { id } => {
                self.hydrate_visible_stream(id, window, cx);
                if let Some(cell) = self.runs.get(id).and_then(|view| view.run.cell.as_deref()) {
                    self.remeasure(cell);
                }
                self.remeasure_activity(id);
            }
        }
        cx.notify();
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

    fn request_remote(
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

    pub fn command(&mut self, command: Request, window: &mut Window, cx: &mut Context<Self>) {
        let action = NotebookAction::for_request(&command);
        self.remote(
            move |client| request(&client, command),
            move |this, result, _, _| {
                this.message = result.err().map(|error| explain(action, &error));
            },
            window,
            cx,
        );
    }

    pub fn connected(&self) -> bool {
        self.connection.is_some()
    }

    pub fn actor(&self) -> &str {
        self.connection.as_ref().map_or("", Connection::actor)
    }

    pub fn has_draft(&self) -> bool {
        self.pending_draft.is_some()
    }

    pub fn source_readonly(&self, id: &str) -> bool {
        !self.connected() && self.has_draft() && self.active != id
    }

    pub fn saved_notice(&self) -> Option<&str> {
        self.saved_notice.as_ref().map(|(text, _)| text.as_str())
    }

    pub fn dismiss_notice(&mut self, cx: &mut Context<Self>) {
        self.message = None;
        self.saved_notice = None;
        cx.notify();
    }

    pub fn row_focus(&self, id: &str) -> &FocusHandle {
        &self.row_focus[id]
    }

    fn create_field(
        &mut self,
        id: String,
        source: String,
        revision: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| {
            EditorState::new(window, cx)
                .soft_wrap(true)
                .language("python")
                .default_value(source.clone())
                .placeholder("Enter Python")
        });
        let key = id.clone();
        let subscription =
            cx.subscribe_in(&input, window, move |this, input, event, window, cx| {
                if matches!(event, InputEvent::Change) {
                    #[cfg(target_os = "macos")]
                    if this.active == key && input.read(cx).focus_handle(cx).is_focused(window) {
                        this.input_presentation.request(window);
                    }
                    let lines = input.read(cx).text().lines_len().clamp(1, 13);
                    let Some(field) = this.fields.get_mut(&key) else {
                        return;
                    };
                    let height_changed = std::mem::replace(&mut field.lines, lines) != lines;
                    if height_changed {
                        this.remeasure(&key);
                    }
                    let draft_display_changed = this.active == key && this.note_draft(window, cx);
                    if height_changed || draft_display_changed {
                        cx.notify();
                    }
                } else if matches!(event, InputEvent::Focus) && this.active != key {
                    this.enter(&key, false, window, cx);
                }
            });
        let lines = input.read(cx).text().lines_len().clamp(1, 13);
        self.fields.insert(
            id,
            Field {
                input,
                lines,
                base: source.into(),
                revision,
                conflict: None,
                _subscription: subscription,
            },
        );
    }

    pub fn ensure_field(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.fields.contains_key(id) {
            return;
        }
        if id.is_empty() {
            self.create_field(id.into(), String::new(), None, window, cx);
        } else if let Some(cell) = self.cell(id) {
            self.create_field(
                id.into(),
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
        if self.state.is_none() || self.path != state.path {
            self.path.clone_from(&state.path);
            crate::notebook_path_changed(window.window_handle(), self.path.as_deref(), cx);
            set_document_title(self.path.as_deref(), window);
        }
        self.state = Some(state);
    }

    fn receive(&mut self, state: Snapshot, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .state
            .as_ref()
            .is_some_and(|old| old.id == state.id && old.event > state.event)
        {
            return;
        }
        let source_changed = self.state.as_ref().is_none_or(|old| {
            old.id != state.id
                || old.path != state.path
                || old.cells.len() != state.cells.len()
                || old
                    .cells
                    .iter()
                    .zip(&state.cells)
                    .any(|(prior, cell)| prior.id != cell.id || prior.revision != cell.revision)
        });
        let existing: HashSet<_> = state.cells.iter().map(|cell| cell.id.as_str()).collect();
        let missing: Vec<_> = self
            .fields
            .keys()
            .filter(|id| !id.is_empty() && !existing.contains(id.as_str()))
            .cloned()
            .collect();
        for id in missing {
            self.retain_deleted_field(&id, cx);
        }
        for cell in &state.cells {
            self.sync_field(cell, window, cx);
        }
        self.set_state(state, window, cx);
        self.reconcile_rows(cx);
        if source_changed {
            self.agent_sources_changed(cx);
        }
    }

    fn sync_field(&mut self, cell: &Cell, window: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = self.fields.get_mut(&cell.id) else {
            return;
        };
        if field.revision == Some(cell.revision)
            || field.dirty(&cell.id, cx)
            || self.active == cell.id && self.editor.prompt().is_some()
            || composing(&field.input, window, cx)
        {
            return;
        }
        field.base = Arc::from(cell.source.as_str());
        field.revision = Some(cell.revision);
        field.conflict = None;
        let offset = replace_source(&field.input, &cell.source, window, cx);
        if self.active == cell.id {
            self.editor
                .sync(&cell.source, offset, self.editor.mode() == Mode::Insert);
        }
    }

    fn retain_deleted_field(&mut self, id: &str, cx: &App) {
        if self.fields.get(id).is_some_and(|field| field.dirty(id, cx)) {
            return;
        }
        self.fields.remove(id);
        if self.active == id {
            self.active.clear();
        }
    }

    fn reconcile_rows(&mut self, cx: &mut Context<Self>) {
        let Some(state) = &self.state else { return };
        let mut ids: Vec<String> = state.cells.iter().map(|cell| cell.id.clone()).collect();
        if !self.active.is_empty()
            && !ids.contains(&self.active)
            && self.fields.contains_key(&self.active)
        {
            ids.push(self.active.clone());
        }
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
        self.row_focus
            .retain(|id, _| self.positions.contains_key(id));
        let focus = ids[common_start..ids.len() - common_end].iter().map(|id| {
            Some(
                self.row_focus
                    .entry(id.clone())
                    .or_insert_with(|| cx.focus_handle())
                    .clone(),
            )
        });
        self.scroll
            .splice_focusable(common_start..self.rows.len() - common_end, focus);
        if let Some(index) = anchor.and_then(|id| self.positions.get(id)).copied() {
            self.scroll.scroll_to(ListOffset {
                item_ix: index,
                offset_in_item: top.offset_in_item,
            });
        }
        self.rows = ids;
    }

    fn remeasure(&self, id: &str) {
        if let Some(index) = self.positions.get(id).copied() {
            self.scroll.remeasure_items(index..index + 1);
        }
    }

    fn note_draft(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        let was_unsaved = self.has_draft();
        let next = self.fields.get(&self.active).and_then(|field| {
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
            if self.has_draft() {
                self.close_after_draft = false;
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
                .is_some_and(|range| range.count != 0)
            || self.agents.inline_cell() == Some(self.active.as_str());
        if cell_label_changed {
            self.remeasure(&self.active);
        }
        cell_label_changed || !self.connected() || !self.state.as_ref().is_some_and(Snapshot::dirty)
    }

    fn schedule_draft(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.pending_draft == self.draft_saved || self.sending_draft || !self.connected() {
            self.draft_timer.take();
            return;
        }
        self.start_draft_timer(window, cx, Self::send_draft);
    }

    fn start_draft_timer(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
        flush: fn(&mut Self, &Window, &mut Context<Self>),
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

    fn send_draft(&mut self, window: &Window, cx: &mut Context<Self>) {
        let sent = self.pending_draft.clone();
        self.sending_draft = true;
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
                this.sending_draft = false;
                match result {
                    Ok(_) => {
                        this.draft_saved = sent;
                        if !this.finish_close_after_save(window, cx) {
                            this.schedule_draft(window, cx);
                        }
                    }
                    Err(error) => {
                        this.close_after_draft = false;
                        this.message = Some(explain(NotebookAction::StoreDraft, &error));
                        cx.notify();
                    }
                }
            },
            window,
            cx,
        );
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

    fn open_recovered_draft(&mut self, draft: Draft, window: &mut Window, cx: &mut Context<Self>) {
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
            self.create_field(
                id.clone(),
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
        field
            .input
            .update(cx, |input, cx| input.set_value(draft.source, window, cx));
        self.active.clone_from(&id);
        self.reconcile_rows(cx);
        self.enter_now(&id, true, true, window, cx);
        // Claim exactly the selected recovery text before subsequent typing can change it.
        if self.connected() {
            self.draft_timer.take();
            self.send_draft(window, cx);
        }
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

    fn publish(&mut self, run: bool, finish: Action, window: &mut Window, cx: &mut Context<Self>) {
        if self.publishing {
            return;
        }
        let id = self.active.clone();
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
            return;
        }
        let run_id = run.then(|| uuid::Uuid::new_v4().to_string());
        let submission = match self.cell(&id) {
            Some(cell) if dirty => {
                let source = if Some(cell.revision) == field.revision {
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
            self.message = Some("Reconnect before publishing your draft.".into());
            cx.notify();
            return;
        }
        self.submit_cell(
            submission,
            Box::new(move |this, accepted, window, cx| {
                if this.reconcile_publish_reply(&id, draft, accepted, window, cx) {
                    finish(this, window, cx);
                }
            }),
            window,
            cx,
        );
    }

    fn submit_cell(
        &mut self,
        submission: CellSubmission,
        finish: CellAction,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.publishing = true;
        self.remote(
            move |client| request(&client, Request::SubmitCell { submission }),
            move |this, result, window, cx| this.published(result, finish, window, cx),
            window,
            cx,
        );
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
                self.reset_publish();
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
            || self.active == id && self.editor.prompt().is_some();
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
            let offset = replace_source(&field.input, &source, window, cx);
            if self.active == id {
                self.editor
                    .sync(&source, offset, self.editor.mode() == Mode::Insert);
            }
        }
        self.note_draft(window, cx);
        !keep_input
    }

    fn finish_published(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(action), Some(state)) = (&self.after_publish, &self.state) else {
            return;
        };
        if state.id != action.accepted.cursor.session {
            self.reset_publish();
            self.message = Some("The session changed while processing the cell edit.".into());
            return;
        }
        if state.event < action.accepted.cursor.sequence {
            return;
        }
        let PublishedAction { accepted, finish } =
            self.after_publish.take().expect("accepted cell action");
        self.publishing = false;
        if self.cell(&accepted.id).is_some() {
            self.message = None;
            finish(self, accepted, window, cx);
        } else {
            self.message =
                Some("The cell was deleted while the session processed the edit.".into());
        }
    }

    fn reset_publish(&mut self) {
        self.publishing = false;
        self.after_publish = None;
    }

    fn show_conflict(
        &mut self,
        id: &str,
        published: Option<String>,
        revision: Option<u64>,
        cx: &mut Context<Self>,
    ) {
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

    pub fn resolve_draft(
        &mut self,
        id: &str,
        take_draft: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.publishing {
            return;
        }
        let Some(field) = self.fields.get_mut(id) else {
            return;
        };
        if take_draft && self.connection.is_none() {
            self.message = Some("Reconnect to Python before keeping your edits.".into());
            cx.notify();
            return;
        }
        let conflict = field.conflict.as_ref();
        if conflict.is_none_or(|conflict| conflict.revision.is_none()) {
            if take_draft {
                let source = field.input.read(cx).value().to_string();
                let id = id.to_owned();
                self.submit_cell(
                    CellSubmission::Add {
                        kind: CellKind::Code,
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
        }
        let conflict = field
            .conflict
            .take()
            .expect("published conflict has a revision");
        let published = conflict.published.expect("published conflict has source");
        field.revision = conflict.revision;
        field.base = Arc::from(published.as_str());
        self.message = None;
        if take_draft {
            self.note_draft(window, cx);
            self.publish(false, Box::new(|_, _, _| {}), window, cx);
        } else {
            let offset = replace_source(&field.input, &published, window, cx);
            if self.active == id {
                self.editor
                    .sync(&published, offset, self.editor.mode() == Mode::Insert);
            }
            self.remeasure(id);
            self.note_draft(window, cx);
            cx.notify();
        }
    }

    fn discard_deleted(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.fields.remove(id);
        if self.active == id {
            self.active.clear();
            self.reconcile_rows(cx);
            self.enter_now(EMPTY_CELL, true, true, window, cx);
        }
        self.message = None;
        self.note_draft(window, cx);
        cx.notify();
    }

    pub fn enter(&mut self, id: &str, insert: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.source_readonly(id) {
            return;
        }
        if self.active != id {
            let target = id.to_owned();
            self.publish(
                false,
                Box::new(move |this, window, cx| {
                    this.enter_now(&target, insert, true, window, cx);
                }),
                window,
                cx,
            );
            if self.active != id
                && let Some(field) = self.fields.get(&self.active)
            {
                field.input.read(cx).focus_handle(cx).focus(window, cx);
            }
        } else {
            self.enter_now(id, insert, false, window, cx);
        }
    }

    fn enter_now(
        &mut self,
        id: &str,
        insert: bool,
        reveal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_field(id, window, cx);
        let Some(field) = self.fields.get(id) else {
            return;
        };
        let input = field.input.read(cx);
        let source = input.value();
        let offset = input.cursor();
        let handle = input.focus_handle(cx);
        self.active = id.into();
        let insert = insert || self.editing_mode == EditingMode::Standard;
        self.editor.sync(&source, offset, insert);
        self.editor.position(offset, insert);
        if reveal && !self.row_visible(self.row(id)) {
            self.scroll.scroll_to(ListOffset {
                item_ix: self.row(id),
                offset_in_item: px(0.),
            });
        }
        handle.focus(window, cx);
        self.note_draft(window, cx);
        cx.notify();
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

    fn row_visible(&self, row: usize) -> bool {
        self.scroll.bounds_for_item(row).is_some_and(|bounds| {
            let viewport = self.scroll.viewport_bounds();
            bounds.bottom() > viewport.top() && bounds.top() < viewport.bottom()
        })
    }

    pub fn click_source(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.enter(id, true, window, cx);
    }

    pub fn run_cell(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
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
                    this.enter_now(&id, false, false, window, cx);
                    if this.active == id {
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

    pub fn add_cell(&mut self, index: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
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
                        kind: CellKind::Code,
                        source: String::new(),
                        index,
                        run: None,
                    },
                    Box::new(|this, accepted, window, cx| {
                        if !this.has_draft() {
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

    pub fn delete_cell(
        &mut self,
        id: String,
        revision: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
                let cell = id.clone();
                this.remote(
                    move |client| request(&client, Request::Delete { cell, revision }),
                    move |this, result, window, cx| match result {
                        Ok(_) => {
                            this.fields.remove(&id);
                            if this.active == id {
                                this.active.clear();
                                this.enter_now(EMPTY_CELL, true, false, window, cx);
                            }
                            this.reconcile_rows(cx);
                        }
                        Err(error) => this.message = Some(explain(NotebookAction::Delete, &error)),
                    },
                    window,
                    cx,
                );
            });
        })
        .detach();
    }

    pub fn refresh_editing_mode(&mut self, cx: &App) {
        let mode = EditingMode::current(cx);
        if self.editing_mode == mode {
            return;
        }
        self.editing_mode = mode;
        self.editor = Editor::new("", true);
        if mode == EditingMode::Vim
            && let Some(field) = self.fields.get(&self.active)
        {
            let input = field.input.read(cx);
            self.editor.sync(&input.value(), input.cursor(), true);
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
        if self.editing_mode == EditingMode::Vim && self.editor.prompt().is_some() {
            self.vim_key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                window,
                cx,
            );
        } else if action.secondary || action.shift {
            let id = self.active.clone();
            self.run_cell(&id, window, cx);
        } else {
            return;
        }
        cx.stop_propagation();
    }

    pub fn keyboard(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_editing_mode(cx);
        let Some(field) = self.fields.get(&self.active) else {
            return;
        };
        let field_focused = field.input.read(cx).focus_handle(cx).is_focused(window);
        let key = &event.keystroke;
        let modifiers = key.modifiers;
        let vim = self.editing_mode == EditingMode::Vim;
        if !field_focused && !self.focus.is_focused(window) {
            return;
        }
        if vim && field_focused && self.editor.prompt().is_some() {
            if let Some(edit_key) = editor_key(event)
                && !modifiers.platform
            {
                self.vim_key(edit_key, window, cx);
            } else {
                return;
            }
        } else if field_focused && composing(&field.input, window, cx) {
            return;
        } else if key.key == "enter"
            && !modifiers.alt
            && !modifiers.function
            && (modifiers.shift || modifiers.platform || modifiers.control)
        {
            let id = self.active.clone();
            self.run_cell(&id, window, cx);
        } else if modifiers.platform {
            return;
        } else if modifiers.control
            && key.key == "c"
            && let Some(id) = self.state.as_ref().and_then(|state| state.active.clone())
        {
            self.command(Request::Interrupt { id }, window, cx);
        } else if vim && modifiers.control && key.key == "d" && self.editor.mode() == Mode::Normal {
            self.publish(
                false,
                Box::new(|this, window, cx| this.focus.focus(window, cx)),
                window,
                cx,
            );
        } else if !field_focused {
            match key.key.as_str() {
                "enter" => {
                    let id = self.active.clone();
                    self.enter(&id, false, window, cx);
                }
                "j" | "k" if !vim => return,
                "j" | "down" | "k" | "up" => {
                    let row = self.row(&self.active);
                    let down = key.key == "j" || key.key == "down";
                    let last = self.rows.len().saturating_sub(1);
                    let next = if down {
                        row.saturating_add(1).min(last)
                    } else {
                        row.saturating_sub(1)
                    };
                    if let Some(id) = self.rows.get(next).cloned() {
                        if self.source_readonly(&id) {
                            return;
                        }
                        self.ensure_field(&id, window, cx);
                        self.active = id;
                        if !self.row_visible(next) {
                            self.scroll.scroll_to(ListOffset {
                                item_ix: next,
                                offset_in_item: px(0.),
                            });
                        }
                        cx.notify();
                    }
                }
                _ => return,
            }
        } else {
            if !vim || self.editor.mode() == Mode::Insert && key.key != "escape" {
                return;
            }
            let Some(edit_key) = editor_key(event) else {
                return;
            };
            self.vim_key(edit_key, window, cx);
        }
        window.prevent_default();
        cx.stop_propagation();
    }

    fn vim_key(&mut self, key: KeyEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = self.fields.get(&self.active) else {
            return;
        };
        let input = field.input.clone();
        let previous_mode = self.editor.mode();
        let search_open = self.editor.prompt().is_some();
        if self.editor.mode() == Mode::Insert {
            let native = input.read(cx);
            self.editor.sync(&native.value(), native.cursor(), true);
        }
        let error = self.editor.key(key).err();
        let mut redraw = error.is_some();
        if let Some(error) = error {
            self.message = Some(explain(NotebookAction::Edit, &error));
        }
        let search_active = self.editor.prompt().is_some();
        if !search_active {
            let source = self.editor.source();
            let offset = self.editor.cursor();
            let selection = self.editor.selection().unwrap_or(offset..offset);
            input.update(cx, |input, cx| {
                if input.text() != source.as_str() {
                    input.replace_all(source, window, cx);
                }
                input.set_selected_range_with_direction(
                    selection.clone(),
                    offset == selection.start,
                    cx,
                );
            });
            redraw |= self.note_draft(window, cx);
            if search_open
                && let Some(cell) = self.cell(&self.active).filter(|cell| {
                    Some(cell.revision) != field_revision(&self.fields, &self.active)
                })
            {
                let cell = cell.clone();
                self.sync_field(&cell, window, cx);
            }
        }
        if search_open || search_active {
            self.remeasure(&self.active);
            redraw = true;
        }
        if redraw || previous_mode != self.editor.mode() {
            cx.notify();
        }
    }

    pub fn save(
        &mut self,
        save_as: bool,
        close: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.connected() || self.state.is_none() {
            self.message = Some("Reconnect to Python before saving this notebook.".into());
            cx.notify();
            return;
        }
        self.publish(
            false,
            Box::new(move |this, window, cx| this.choose_save(save_as, close, window, cx)),
            window,
            cx,
        );
    }

    fn choose_save(
        &mut self,
        save_as: bool,
        close: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if save_as || self.path.is_none() {
            let directory = self
                .path
                .as_deref()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
                .or_else(std::env::home_dir)
                .unwrap_or_else(|| PathBuf::from("."));
            let suggested = self
                .path
                .as_deref()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str())
                .unwrap_or("Untitled.tb");
            let answer = cx.prompt_for_new_path(&directory, Some(suggested));
            cx.spawn_in(window, async move |weak, cx| {
                let Ok(answer) = answer.await else { return };
                let _ = weak.update_in(cx, |this, window, cx| match answer {
                    Ok(Some(path)) => this.save_snapshot(Some(path), close, window, cx),
                    Err(error) => {
                        this.message = Some(explain(NotebookAction::ChooseFile, &error));
                        cx.notify();
                    }
                    Ok(None) => {}
                });
            })
            .detach();
        } else {
            self.save_snapshot(None, close, window, cx);
        }
    }

    fn save_snapshot(
        &mut self,
        path: Option<PathBuf>,
        close: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(revision) = self.state.as_ref().map(|state| state.revision) else {
            return;
        };
        self.remote(
            move |client| {
                request(
                    &client,
                    Request::Save {
                        revision,
                        path,
                        overwrite: false,
                    },
                )
            },
            move |this, result, window, cx| this.saved(result, close, window, cx),
            window,
            cx,
        );
    }

    fn saved(
        &mut self,
        result: Result<Reply>,
        close: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(Reply::Saved { path, .. }) => {
                crate::refresh_recent(cx);
                self.message = None;
                let name = path
                    .file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy();
                let timer = cx.background_executor().timer(Duration::from_secs(4));
                let task = cx.spawn_in(window, async move |weak, cx| {
                    timer.await;
                    let _ = weak.update_in(cx, |this, _, cx| {
                        this.saved_notice = None;
                        cx.notify();
                    });
                });
                self.saved_notice = Some((format!("Saved {name}"), task));
                if close && !self.has_draft() {
                    self.close_after_draft = true;
                    if !self.finish_close_after_save(window, cx) {
                        self.schedule_draft(window, cx);
                    }
                }
            }
            Ok(_) => self.message = Some("The session did not confirm the save.".into()),
            Err(error) => self.message = Some(explain(NotebookAction::Save, &error)),
        }
    }

    fn finish_close_after_save(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.close_after_draft && self.draft_saved.is_none() && !self.sending_draft {
            self.close_after_draft = false;
            self.finish_close(window, cx);
            true
        } else {
            false
        }
    }

    pub fn ask_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.closing || self.close_after_draft {
            return false;
        }
        if self.publishing {
            self.message = Some("The session is publishing the current cell.".into());
            cx.notify();
            return false;
        }
        self.closing = true;
        cx.defer_in(window, |this, window, cx| {
            this.closing = false;
            this.check_agent_before_leaving(window, cx, Box::new(Self::confirm_close));
        });
        false
    }

    fn finish_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.check_agent_before_leaving(window, cx, Box::new(Self::remove_window));
    }

    fn remove_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.detach_agent_window(window, cx);
        window.remove_window();
    }

    fn confirm_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.state.as_ref() else {
            self.remove_window(window, cx);
            return;
        };
        let facts = CloseFacts::new(state, self.has_draft(), self.connected());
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
                if will_close && let Some(state) = this.state.as_ref() {
                    let now = CloseFacts::new(state, this.has_draft(), this.connected());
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
                    Some(CloseChoice::Reconnect) => this.connect(None, window, cx),
                    Some(CloseChoice::Close { discard }) => {
                        let discard = *discard;
                        this.check_agent_before_leaving(
                            window,
                            cx,
                            Box::new(move |this, window, cx| {
                                this.close_editor(discard, window, cx);
                            }),
                        );
                    }
                    _ => {}
                }
            });
        })
        .detach();
    }

    fn close_editor(&mut self, discard: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.connected() {
            self.remove_window(window, cx);
            return;
        }
        self.remote(
            move |client| request(&client, Request::CloseEditor { discard }),
            |this, result, window, cx| match result {
                Ok(Reply::Ok) => this.finish_close(window, cx),
                Ok(_) => this.message = Some("The session did not confirm the close.".into()),
                Err(error) => this.message = Some(explain(NotebookAction::Close, &error)),
            },
            window,
            cx,
        );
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

fn field_revision(fields: &HashMap<String, Field>, id: &str) -> Option<u64> {
    fields.get(id).and_then(|field| field.revision)
}

fn composing(input: &Entity<EditorState>, window: &mut Window, cx: &mut App) -> bool {
    input.update(cx, |input, cx| {
        input.marked_text_range(window, cx).is_some()
    })
}

fn replace_source(
    input: &Entity<EditorState>,
    source: &str,
    window: &mut Window,
    cx: &mut App,
) -> usize {
    input.update(cx, |input, cx| {
        let cursor = input.cursor();
        if input.text() != source {
            let selection = input.selected_range();
            let reversed = cursor == selection.start;
            let start = source.floor_char_boundary(selection.start.min(source.len()));
            let end = source.floor_char_boundary(selection.end.min(source.len()));
            input.set_value(source.to_owned(), window, cx);
            input.set_selected_range_with_direction(start..end, reversed, cx);
        }
        input.cursor()
    })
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
mod tests;
