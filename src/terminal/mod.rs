use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::{IsTerminal, stdout},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::{style::Style, text::Line};

use turbobook::{
    client::{Attachment, Client},
    editor::{Editor, Mode},
    feedback::Action,
    protocol::{
        ActorKind, Cell, CellKind, CellState, Cursor, Draft, ErrorCause, Lifetime, Pause, Reply,
        Request, RunState, SessionRefusal, SessionState,
    },
};

mod commands;
mod highlight;
mod output;
mod palette;
mod publish;
mod render;
mod stream;

use palette::PaletteCommand;
pub(crate) use render::visible_text;
use render::{
    InlineScreen, TerminalGuard, cell_numbers, color_enabled, desired_viewport_height, draw,
    output_lines, pause_label, python_label, run_label, source_choice, stream_style, style_action,
    style_code_header, style_emphasis, style_error, style_green, style_markdown_header,
    style_muted, style_warning,
};
use stream::StreamReader;

const INITIAL_HEIGHT: u16 = 3;
const IDLE_POLL: Duration = Duration::from_millis(40);
const ACTIVE_POLL: Duration = Duration::from_millis(20);
const DRAFT_DEBOUNCE: Duration = Duration::from_millis(100);
const SPINNER_INTERVAL: Duration = Duration::from_millis(90);
const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ViewMode {
    Repl,
    Overview,
}

#[derive(Clone)]
struct Target {
    id: String,
    kind: CellKind,
    revision: u64,
    base: String,
    sql_connection: Option<String>,
    sql_into: Option<String>,
}

impl From<&CellState> for Target {
    fn from(cell: &CellState) -> Self {
        Self {
            id: cell.id.clone(),
            kind: cell.kind,
            revision: cell.revision,
            base: cell.source.clone(),
            sql_connection: cell.sql_connection.clone(),
            sql_into: cell.sql_into.clone(),
        }
    }
}

impl From<&Cell> for Target {
    fn from(cell: &Cell) -> Self {
        Self {
            id: cell.id.clone(),
            kind: cell.kind,
            revision: cell.revision,
            base: cell.source.clone(),
            sql_connection: cell.sql_connection.clone(),
            sql_into: cell.sql_into.clone(),
        }
    }
}

enum Focus {
    Input,
    Cells {
        id: Option<String>,
        deleting: bool,
    },
    Command(String, Box<Focus>),
    Palette {
        query: String,
        selected: usize,
        previous: Box<Focus>,
    },
    Stdin {
        run: String,
        sequence: u64,
        prompt: String,
        password: bool,
        input: String,
        previous: Box<Focus>,
    },
    Recent {
        paths: Vec<PathBuf>,
        index: usize,
    },
    Recovery,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingSqlConnection {
    connection: String,
    min_revision: u64,
}

impl PendingSqlConnection {
    fn new(connection: impl Into<String>, min_revision: u64) -> Self {
        Self {
            connection: connection.into(),
            min_revision,
        }
    }

    fn as_str(&self) -> &str {
        &self.connection
    }
}

struct Notebook {
    client: Client,
    attachment: Attachment,
    stream: StreamReader,
    cursor: Cursor,
    state: SessionState,
    cells: Vec<CellState>,
    runs: HashMap<String, RunState>,
    run_order: Vec<String>,
    fetched_run_outputs: HashMap<String, usize>,
    cell_previews: HashMap<String, (bool, String)>,
    editor: Editor,
    target: Option<Target>,
    draft_kind: CellKind,
    insert_at: Option<usize>,
    focus: Focus,
    notice: String,
    last_draft: Option<Draft>,
    conflict: Option<Target>,
    reviewed_pause: Option<Pause>,
    started: HashSet<String>,
    finished_runs: HashSet<String>,
    streams: BTreeMap<String, (Option<String>, output::StreamBuffer, Style)>,
    has_scrollback: bool,
    spinner_index: usize,
    last_spin: Instant,
    draft_dirty_since: Option<Instant>,
    view_mode: ViewMode,
    overview_scroll: usize,
    overview_output: Vec<Line<'static>>,
    pending_scrollback: Vec<Line<'static>>,
    default_sql_connection: String,
    pending_sql_connections: HashMap<String, PendingSqlConnection>,
}

struct KeyResult {
    exit: bool,
    redraw: bool,
}

#[derive(Debug)]
struct PublishOutcome {
    id: Option<String>,
    expect_cell_rev: Option<(String, u64)>,
    mutated_seq: Option<u64>,
    is_markdown_submit: bool,
}

impl Notebook {
    fn open(path: Option<&Path>, python: Option<&Path>) -> Result<Self> {
        let client = Client::open(path, Lifetime::Editor, python)?;
        let attachment = client.attach_as(ActorKind::Terminal)?;
        let client = client.named(attachment.id().to_owned());
        let (stream, projection) = StreamReader::open(client.clone())?;
        let focus = if projection.state.recovery_available {
            Focus::Recovery
        } else {
            Focus::Input
        };
        let mut notebook = Self {
            client,
            attachment,
            stream,
            cursor: projection.cursor.clone(),
            state: projection.state.clone(),
            cells: Vec::new(),
            runs: HashMap::new(),
            run_order: Vec::new(),
            fetched_run_outputs: HashMap::new(),
            cell_previews: HashMap::new(),
            editor: Editor::new("", true),
            target: None,
            draft_kind: CellKind::Code,
            insert_at: None,
            focus,
            notice: String::new(),
            last_draft: None,
            conflict: None,
            reviewed_pause: None,
            started: HashSet::new(),
            finished_runs: HashSet::new(),
            streams: BTreeMap::new(),
            has_scrollback: false,
            spinner_index: 0,
            last_spin: Instant::now(),
            draft_dirty_since: None,
            view_mode: ViewMode::Repl,
            overview_scroll: 0,
            overview_output: Vec::new(),
            pending_scrollback: Vec::new(),
            default_sql_connection: "local".into(),
            pending_sql_connections: HashMap::new(),
        };
        let mut ignored = Vec::new();
        notebook.apply_projection(projection, true, &mut ignored);
        analyze_focus(&mut notebook);
        Ok(notebook)
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_stdin_key(
        &mut self,
        key: KeyEvent,
        run: String,
        sequence: u64,
        prompt: String,
        password: bool,
        mut input: String,
        previous: Box<Focus>,
    ) -> Result<KeyResult> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Enter => {
                let reply = self.request(Request::StdinReply {
                    run: run.clone(),
                    text: input.clone(),
                    sequence: Some(sequence),
                });
                match reply {
                    Ok(_) => {
                        self.state.stdin_prompt = None;
                        self.focus = *previous;
                        return Ok(KeyResult {
                            exit: false,
                            redraw: true,
                        });
                    }
                    Err(error) => {
                        let same_prompt = self.state.active.as_deref() == Some(run.as_str())
                            && self
                                .state
                                .stdin_prompt
                                .as_ref()
                                .is_some_and(|p| p.run == run && p.sequence == sequence);
                        if !same_prompt {
                            if self
                                .state
                                .stdin_prompt
                                .as_ref()
                                .is_some_and(|p| p.run == run && p.sequence == sequence)
                            {
                                self.state.stdin_prompt = None;
                            }
                            self.focus = *previous;
                            analyze_focus(self);
                        } else {
                            self.focus = Focus::Stdin {
                                run,
                                sequence,
                                prompt,
                                password,
                                input,
                                previous,
                            };
                        }
                        return Err(error);
                    }
                }
            }
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Char('u') if ctrl => {
                input.clear();
            }
            KeyCode::Char(character) if !ctrl => {
                input.push(character);
            }
            _ => {}
        }
        self.focus = Focus::Stdin {
            run,
            sequence,
            prompt,
            password,
            input,
            previous,
        };
        Ok(KeyResult {
            exit: false,
            redraw: true,
        })
    }

    fn clear_stdin_focus(&mut self) {
        self.state.stdin_prompt = None;
        if matches!(self.focus, Focus::Stdin { .. }) {
            let focus = std::mem::replace(&mut self.focus, Focus::Input);
            if let Focus::Stdin { previous, .. } = focus {
                self.focus = *previous;
            }
        }
    }

    fn dirty(&self) -> bool {
        self.state.revision != self.state.saved_revision
    }

    fn active_kind(&self) -> CellKind {
        self.target
            .as_ref()
            .map_or(self.draft_kind, |target| target.kind)
    }

    fn request(&self, request: Request) -> Result<Reply> {
        let action = Action::for_request(&request);
        self.client
            .call_as(request, self.attachment.id())
            .and_then(Reply::checked)
            .map_err(|error| anyhow::anyhow!(action.message(&error)))
    }

    fn request_raw(&self, request: Request) -> Result<Reply> {
        self.client
            .call_as(request, self.attachment.id())
            .and_then(Reply::checked)
    }

    fn draft(&self) -> Option<Draft> {
        if matches!(self.focus, Focus::Recovery) {
            return None;
        }
        let source = self.editor.source();
        let base = self
            .target
            .as_ref()
            .map_or("", |target| target.base.as_str());
        (source != base).then(|| Draft {
            cell: self.target.as_ref().map(|target| target.id.clone()),
            base_revision: self.target.as_ref().map(|target| target.revision),
            base: base.to_owned(),
            source,
        })
    }

    fn send_draft(&mut self) -> Result<()> {
        let draft = self.draft();
        if self.last_draft != draft {
            self.request(Request::Draft {
                draft: draft.clone(),
            })?;
            self.last_draft = draft;
        }
        self.draft_dirty_since = None;
        Ok(())
    }

    fn activate(&mut self, target: Option<Target>, insert: bool, insert_at: Option<usize>) {
        self.editor = Editor::new(
            target.as_ref().map_or("", |target| target.base.as_str()),
            insert,
        );
        self.draft_kind = target.as_ref().map_or(CellKind::Code, |target| target.kind);
        self.target = target;
        self.insert_at = insert_at;
        self.focus = Focus::Input;
        self.conflict = None;
    }

    fn open_command(&mut self) {
        let previous = std::mem::replace(&mut self.focus, Focus::Input);
        self.focus = Focus::Command(String::new(), Box::new(previous));
    }

    fn open_palette(&mut self) {
        let previous = std::mem::replace(&mut self.focus, Focus::Input);
        self.focus = Focus::Palette {
            query: String::new(),
            selected: 0,
            previous: Box::new(previous),
        };
    }

    fn current_cell_for_op(&self) -> Option<CellState> {
        if let Some(target) = &self.target
            && let Some(cell) = self.cells.iter().find(|cell| cell.id == target.id)
        {
            return Some(cell.clone());
        }
        if let Focus::Cells { id: Some(id), .. } = &self.focus
            && let Some(cell) = self.cells.iter().find(|cell| cell.id == *id)
        {
            return Some(cell.clone());
        }
        None
    }

    fn adopt_target_cell(&mut self, cell: &Cell) {
        let next_target = Target::from(cell);
        if self.editor.source() != next_target.base {
            self.editor.sync(
                &next_target.base,
                self.editor.cursor(),
                self.editor.mode() == Mode::Insert,
            );
        }
        self.target = Some(next_target);
        self.draft_kind = cell.kind;
    }
}

fn is_cause(error: &anyhow::Error, expected: ErrorCause) -> bool {
    error
        .downcast_ref::<SessionRefusal>()
        .and_then(|refusal| refusal.cause)
        == Some(expected)
}

fn analyze_focus(notebook: &mut Notebook) {
    if notebook.stream.disconnected {
        notebook.clear_stdin_focus();
    } else if let Some(prompt) = notebook
        .state
        .stdin_prompt
        .clone()
        .filter(|prompt| notebook.state.active.as_deref() == Some(prompt.run.as_str()))
    {
        match &mut notebook.focus {
            Focus::Stdin {
                run,
                sequence,
                prompt: current_prompt,
                password: current_password,
                ..
            } if *run == prompt.run && *sequence == prompt.sequence => {
                *current_prompt = prompt.prompt;
                *current_password = prompt.password;
            }
            Focus::Stdin { .. } => {
                let focus = std::mem::replace(&mut notebook.focus, Focus::Input);
                if let Focus::Stdin { previous, .. } = focus {
                    notebook.focus = Focus::Stdin {
                        run: prompt.run,
                        sequence: prompt.sequence,
                        prompt: prompt.prompt,
                        password: prompt.password,
                        input: String::new(),
                        previous,
                    };
                }
            }
            Focus::Recovery => {}
            _ => {
                let previous = std::mem::replace(&mut notebook.focus, Focus::Input);
                notebook.focus = Focus::Stdin {
                    run: prompt.run,
                    sequence: prompt.sequence,
                    prompt: prompt.prompt,
                    password: prompt.password,
                    input: String::new(),
                    previous: Box::new(previous),
                };
            }
        }
    } else if matches!(notebook.focus, Focus::Stdin { .. }) {
        let focus = std::mem::replace(&mut notebook.focus, Focus::Input);
        if let Focus::Stdin { previous, .. } = focus {
            notebook.focus = *previous;
        }
    }

    if let Focus::Cells { id, .. } = &notebook.focus {
        let active_conflict = notebook.conflict.as_ref().is_some_and(|conflict| {
            id.as_deref() == Some(conflict.id.as_str())
                || notebook
                    .target
                    .as_ref()
                    .is_some_and(|target| target.id == conflict.id)
        });
        if !active_conflict {
            let current = id
                .as_ref()
                .and_then(|id| notebook.cells.iter().find(|cell| cell.id == *id));
            if current.is_none_or(|cell| {
                notebook.target.as_ref().is_none_or(|target| {
                    target.revision != cell.revision || target.kind != cell.kind
                })
            }) {
                notebook.navigate(current.map(|cell| cell.id.clone()));
            }
        }
    }
}

pub fn run(path: Option<PathBuf>, python: Option<PathBuf>) -> Result<()> {
    ensure!(
        std::io::stdin().is_terminal() && stdout().is_terminal(),
        "the notebook editor requires a terminal"
    );
    let mut notebook = Notebook::open(path.as_deref(), python.as_deref())?;
    let _guard = TerminalGuard::enter()?;
    let mut screen = InlineScreen::new(INITIAL_HEIGHT)?;
    if !notebook.state.recovery_available {
        notebook.show_existing(&mut screen)?;
        notebook.review_pause(&mut screen)?;
    }
    let mut dirty = true;
    let result = (|| -> Result<()> {
        loop {
            match notebook.drain_stream(&mut screen) {
                Ok(updated) => dirty |= updated,
                Err(error) => {
                    if matches!(notebook.focus, Focus::Stdin { .. })
                        || notebook.state.stdin_prompt.is_some()
                    {
                        notebook.clear_stdin_focus();
                        dirty = true;
                    }
                    if notebook.notice != error.to_string() {
                        notebook.notice = error.to_string();
                        dirty = true;
                    }
                }
            }
            if notebook
                .draft_dirty_since
                .is_some_and(|since| since.elapsed() >= DRAFT_DEBOUNCE)
                && let Err(error) = notebook.send_draft()
                && notebook.notice != error.to_string()
            {
                notebook.notice = error.to_string();
                dirty = true;
            }
            if notebook.state.active.is_some() && notebook.last_spin.elapsed() >= SPINNER_INTERVAL {
                notebook.spinner_index = (notebook.spinner_index + 1) % SPINNER_FRAMES.len();
                notebook.last_spin = Instant::now();
                dirty = true;
            }
            if dirty {
                draw(&mut screen, &mut notebook)?;
                dirty = false;
            }
            let wait = if notebook.state.active.is_some() {
                ACTIVE_POLL
            } else {
                IDLE_POLL
            };
            if !event::poll(wait)? {
                continue;
            }
            let input = event::read()?;
            if matches!(input, Event::Key(_) | Event::Paste(_))
                && !matches!(notebook.focus, Focus::Stdin { .. })
            {
                notebook.draft_dirty_since.get_or_insert_with(Instant::now);
            }
            match input {
                Event::Key(key) => match notebook.key(key, &mut screen) {
                    Ok(result) if result.exit => break,
                    Ok(result) => dirty |= result.redraw,
                    Err(error) => {
                        if let Some(latest) = &notebook.conflict {
                            let choice = source_choice(
                                "Your edits",
                                &notebook.editor.source(),
                                "Latest code",
                                &latest.base,
                            );
                            notebook.emit_lines(&mut screen, choice)?;
                        }
                        notebook.notice = error.to_string();
                        dirty = true;
                    }
                },
                Event::Paste(text) => {
                    notebook.notice.clear();
                    match &mut notebook.focus {
                        Focus::Input => {
                            if notebook.editor.insert_text(&text).is_err() {
                                notebook.notice = "Could not paste into this cell.".into();
                            }
                        }
                        Focus::Command(command, _) => command.push_str(text.trim()),
                        Focus::Palette {
                            query, selected, ..
                        } => {
                            query.push_str(text.trim());
                            *selected = 0;
                        }
                        Focus::Stdin { input, .. } => {
                            let sanitized: String = text
                                .chars()
                                .filter(|ch| *ch != '\r' && *ch != '\n')
                                .collect();
                            input.push_str(&sanitized);
                        }
                        _ => {}
                    }
                    dirty = true;
                }
                Event::Resize(_, _) => {
                    let _ = screen.on_resize();
                    dirty = true;
                }
                _ => {}
            }
        }
        Ok(())
    })();
    screen.cleanup();
    result
}

#[cfg(test)]
mod tests;
