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
mod tests {
    use super::render::*;
    use super::*;
    use ratatui::style::Modifier;
    use std::{
        io::Write,
        os::unix::net::UnixStream,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        thread,
    };
    use turbobook::protocol::{
        CellChange, Outcome, Output, OutputRange, Projection, RunScope, SessionChange, StreamFrame,
    };

    #[test]
    fn python_label_formats_venv_and_binary_names() {
        assert_eq!(python_label(Path::new("")), "no python");
        assert_eq!(python_label(Path::new("/usr/bin/python3")), "python3");
        assert_eq!(
            python_label(Path::new("/tmp/project/.venv/bin/python")),
            "py · .venv"
        );
    }

    #[test]
    fn editor_lines_preserves_syntax_selection_and_unicode_cursor() {
        let mut editor = Editor::new("def f():\n    print('🙂')", false);
        editor
            .key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE))
            .unwrap();
        editor
            .key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE))
            .unwrap();
        let (lines, _, _) = editor_lines(&editor, CellKind::Code, 40, true);
        assert_eq!(lines.len(), 2);
        assert!(
            lines[0].spans[0]
                .style
                .add_modifier
                .contains(Modifier::REVERSED)
        );
        assert_eq!(lines[1].to_string(), "    print('🙂')");
    }

    #[test]
    fn output_lines_labels_execute_result_and_preserves_col_zero_value() {
        let mut data = BTreeMap::new();
        data.insert("text/plain".into(), "42".into());
        let out = Output {
            kind: "execute_result".into(),
            text: Some("42".into()),
            data,
            ..Default::default()
        };
        let lines = output_lines(&out, Some("Out [1]:"), true);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].to_string(), "Out [1]:");
        assert_eq!(lines[1].to_string(), "42");
    }

    #[test]
    fn overview_layout_renders_all_cell_kinds_previews_and_adjusts_scroll() {
        use turbobook::protocol::OutputOwner;

        let make_cell = |id: &str, kind: CellKind, source: &str, conn: Option<&str>| CellState {
            id: id.into(),
            kind,
            source: source.into(),
            revision: 1,
            outputs: OutputRange {
                owner: OutputOwner::Cell {
                    id: id.into(),
                    generation: 1,
                },
                count: 1,
            },
            result_revision: Some(1),
            result_actor: None,
            previous_session: false,
            exec_count: Some(1),
            exec_ms: Some(12),
            collapsed: false,
            output_collapsed: false,
            sql_connection: conn.map(str::to_owned),
            sql_into: (kind == CellKind::Sql).then(|| "df".into()),
            cell_view: None,
        };

        let cells = vec![
            make_cell("c1", CellKind::Code, "x = 41\nx + 1", None),
            make_cell("c2", CellKind::Markdown, "# Notes", None),
            make_cell("c3", CellKind::Sql, "SELECT 1", Some("warehouse")),
        ];
        let mut previews = HashMap::new();
        previews.insert("c1".into(), (false, "42".into()));
        let editor = Editor::new("SELECT 1", false);
        let layout = build_overview_lines(&OverviewParams {
            cells: &cells,
            cell_previews: &previews,
            selected_id: Some("c3"),
            editing_target_id: None,
            editing_new_at: None,
            editor: &editor,
            active_kind: CellKind::Sql,
            default_sql_connection: "warehouse",
            width: 80,
            colored: false,
        });
        let rendered: Vec<String> = layout.lines.iter().map(ToString::to_string).collect();
        assert!(rendered.iter().any(|l| l.contains("In [1]")));
        assert!(rendered.iter().any(|l| l.contains("↳ 42")));
        assert!(rendered.iter().any(|l| l.contains("Md [2]")));
        assert!(
            rendered
                .iter()
                .any(|l| l.contains("› SQL [3] @warehouse → df"))
        );
        assert!(layout.focus_range.1 > layout.focus_range.0);

        // Scroll adjusts cleanly to keep focused range in a small viewport.
        let scrolled = adjust_overview_scroll(0, layout.focus_range, None, 5, layout.lines.len());
        assert!(scrolled > 0);
        assert!(scrolled <= layout.focus_range.0);
    }

    #[test]
    fn format_stdin_prompt_masks_passwords_and_sanitizes_prompts() {
        let (label, masked) = format_stdin_prompt("Token:", "s3cr3t!", true);
        assert_eq!(label, "Token: ");
        assert_eq!(masked, "•••••••");
        assert!(!masked.contains('s'));

        let (default_pw_label, empty_mask) = format_stdin_prompt("", "", true);
        assert_eq!(default_pw_label, "Password: ");
        assert_eq!(empty_mask, "");

        let (plain_label, plain_input) = format_stdin_prompt("Name: ", "Ada", false);
        assert_eq!(plain_label, "Name: ");
        assert_eq!(plain_input, "Ada");
    }

    #[test]
    fn stdin_focus_excludes_drafts_submits_reply_and_clears_on_disconnect() {
        use std::{io::BufRead, os::unix::net::UnixListener};
        use turbobook::protocol::StdinPrompt;

        let dir = tempfile::tempdir().unwrap();
        let session_id = "0123456789abcdef0123456789abcdef";
        let sock_path = dir.path().join(format!("{session_id}.sock"));
        let listener = UnixListener::bind(&sock_path).unwrap();

        fn send_json(stream: &mut UnixStream, value: &impl serde::Serialize) {
            let mut bytes = serde_json::to_vec(value).unwrap();
            bytes.push(b'\n');
            let _ = stream.write_all(&bytes);
            let _ = stream.flush();
        }

        let received = Arc::new(Mutex::new(Vec::<Request>::new()));
        let recorded = received.clone();
        let done = Arc::new(AtomicBool::new(false));
        let server_done = done.clone();
        let server = thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if server_done.load(Ordering::SeqCst) {
                    break;
                }
                let recorded = recorded.clone();
                let stream_done = server_done.clone();
                thread::spawn(move || {
                    let mut reader = std::io::BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else {
                        return;
                    };
                    let Ok(req) = serde_json::from_value::<Request>(val["request"].clone()) else {
                        return;
                    };
                    match req {
                        Request::AttachAs { .. } => {
                            send_json(reader.get_mut(), &Reply::Ok);
                            while !stream_done.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::Subscribe { .. } => {
                            let projection = Projection {
                                cursor: Cursor {
                                    session: session_id.into(),
                                    sequence: 1,
                                },
                                state: SessionState {
                                    path: None,
                                    lifetime: Lifetime::Editor,
                                    python: PathBuf::new(),
                                    revision: 1,
                                    saved_revision: 1,
                                    active: Some("run-1".into()),
                                    pending: Vec::new(),
                                    pause: None,
                                    drafts: Vec::new(),
                                    recovered_drafts: Vec::new(),
                                    recovery_available: false,
                                    editor_count: 1,
                                    unknown_runs: Vec::new(),
                                    stdin_prompt: Some(StdinPrompt {
                                        run: "run-1".into(),
                                        prompt: "Secret: ".into(),
                                        password: true,
                                        sequence: 1,
                                    }),
                                    kernel_pid: None,
                                    kernel_rss_bytes: None,
                                    python_version: None,
                                    vars_generation: 0,
                                    backend: turbobook::colab::KernelBackend::Local,
                                    drive: None,
                                    draft_generation: 0,
                                    kernel_generation: 0,
                                    drive_sync_in_flight: false,
                                    drive_sync_operation_id: None,
                                    last_drive_pull_outcome: None,
                                },
                                cells: Vec::new(),
                                runs: Vec::new(),
                            };
                            send_json(
                                reader.get_mut(),
                                &StreamFrame::Projection(Box::new(projection)),
                            );
                            while !stream_done.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::StdinReply {
                            run,
                            text,
                            sequence,
                        } => {
                            recorded.lock().unwrap().push(Request::StdinReply {
                                run,
                                text,
                                sequence,
                            });
                            send_json(reader.get_mut(), &Reply::Ok);
                        }
                        Request::SetSqlMeta {
                            id,
                            connection,
                            into,
                            expected_revision,
                        } => {
                            recorded.lock().unwrap().push(Request::SetSqlMeta {
                                id,
                                connection,
                                into,
                                expected_revision,
                            });
                            send_json(
                                reader.get_mut(),
                                &Reply::Error {
                                    code: "conflict".into(),
                                    message: "Inherited cells are read-only.".into(),
                                    cause: None,
                                },
                            );
                        }
                        Request::Run {
                            cell,
                            revision,
                            request_id,
                        } => {
                            recorded.lock().unwrap().push(Request::Run {
                                cell,
                                revision,
                                request_id,
                            });
                            send_json(reader.get_mut(), &Reply::Ok);
                        }
                        other => {
                            recorded.lock().unwrap().push(other);
                            send_json(reader.get_mut(), &Reply::Ok);
                        }
                    }
                });
            }
        });

        let test_client = Client::connect_in(dir.path().to_path_buf(), session_id).unwrap();
        let attachment = test_client.attach_as(ActorKind::Terminal).unwrap();
        let named = test_client.named(attachment.id().to_owned());
        let (stream, projection) = StreamReader::open(named.clone()).unwrap();
        let mut notebook = Notebook {
            client: named,
            attachment,
            stream,
            cursor: projection.cursor.clone(),
            state: projection.state.clone(),
            cells: Vec::new(),
            runs: HashMap::new(),
            run_order: Vec::new(),
            fetched_run_outputs: HashMap::new(),
            cell_previews: HashMap::new(),
            editor: Editor::new("existing_code = 1", true),
            target: None,
            draft_kind: CellKind::Code,
            insert_at: None,
            focus: Focus::Input,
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
            default_sql_connection: "warehouse".into(),
            pending_sql_connections: HashMap::new(),
        };
        analyze_focus(&mut notebook);
        assert!(matches!(
            notebook.focus,
            Focus::Stdin {
                ref run,
                sequence: 1,
                password: true,
                ..
            } if run == "run-1"
        ));

        // Typing secret characters into Focus::Stdin must not touch editor/draft.
        for ch in ['p', 'w', '1'] {
            let Focus::Stdin {
                run,
                sequence,
                prompt,
                password,
                input,
                previous,
            } = std::mem::replace(&mut notebook.focus, Focus::Input)
            else {
                panic!("expected Focus::Stdin");
            };
            notebook
                .handle_stdin_key(
                    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                    run,
                    sequence,
                    prompt,
                    password,
                    input,
                    previous,
                )
                .unwrap();
        }
        assert_eq!(notebook.editor.source(), "existing_code = 1");
        assert!(notebook.draft_dirty_since.is_none());

        // Consecutive stdin prompt on the SAME run with incremented sequence clears prior
        // password buffer instead of reusing it.
        notebook.state.stdin_prompt = Some(StdinPrompt {
            run: "run-1".into(),
            prompt: "Name: ".into(),
            password: false,
            sequence: 2,
        });
        analyze_focus(&mut notebook);
        assert!(matches!(
            notebook.focus,
            Focus::Stdin {
                ref run,
                sequence: 2,
                password: false,
                ref input,
                ..
            } if run == "run-1" && input.is_empty()
        ));

        // Type new plain input for sequence 2 and submit.
        for ch in ['a', 'd', 'a'] {
            let Focus::Stdin {
                run,
                sequence,
                prompt,
                password,
                input,
                previous,
            } = std::mem::replace(&mut notebook.focus, Focus::Input)
            else {
                panic!("expected Focus::Stdin");
            };
            notebook
                .handle_stdin_key(
                    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                    run,
                    sequence,
                    prompt,
                    password,
                    input,
                    previous,
                )
                .unwrap();
        }

        // Enter submits StdinReply with sequence: Some(2) and restores previous Focus::Input.
        let Focus::Stdin {
            run,
            sequence,
            prompt,
            password,
            input,
            previous,
        } = std::mem::replace(&mut notebook.focus, Focus::Input)
        else {
            panic!("expected Focus::Stdin");
        };
        notebook
            .handle_stdin_key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                run,
                sequence,
                prompt,
                password,
                input,
                previous,
            )
            .unwrap();
        assert!(matches!(notebook.focus, Focus::Input));
        assert!(notebook.state.stdin_prompt.is_none());

        // Disconnect clears active stdin focus cleanly.
        notebook.state.stdin_prompt = Some(StdinPrompt {
            run: "run-1".into(),
            prompt: "Again: ".into(),
            password: false,
            sequence: 3,
        });
        analyze_focus(&mut notebook);
        assert!(matches!(notebook.focus, Focus::Stdin { sequence: 3, .. }));
        notebook.stream.disconnected = true;
        analyze_focus(&mut notebook);
        assert!(matches!(notebook.focus, Focus::Input));
        assert!(notebook.state.stdin_prompt.is_none());

        // SetSqlMeta failure propagates BEFORE sending Request::Run, retains pending connection,
        // and target stays bound.
        let new_sql_cell = Cell {
            id: "sql-cell-1".into(),
            kind: CellKind::Sql,
            source: "SELECT 1".into(),
            revision: 1,
            outputs: Vec::new(),
            result_revision: None,
            result_actor: None,
            previous_session: false,
            exec_count: None,
            exec_ms: None,
            collapsed: false,
            output_collapsed: false,
            sql_connection: None,
            sql_into: None,
            cell_view: None,
        };
        notebook.target = Some(Target::from(&new_sql_cell));
        let sql_err = notebook
            .configure_sql_cell_connection(new_sql_cell, "warehouse", Some("req-sql-run".into()))
            .unwrap_err();
        assert!(
            sql_err.to_string().contains("Could not apply the edits"),
            "unexpected SQL meta error: {sql_err:#}"
        );
        assert_eq!(
            notebook.target.as_ref().map(|t| t.id.as_str()),
            Some("sql-cell-1")
        );
        assert_eq!(
            notebook
                .pending_sql_connections
                .get("sql-cell-1")
                .map(PendingSqlConnection::as_str),
            Some("warehouse")
        );
        assert_eq!(
            notebook.displayed_sql_connection(Some("sql-cell-1")),
            "warehouse"
        );

        let calls = received.lock().unwrap().clone();
        assert!(calls.contains(&Request::StdinReply {
            run: "run-1".into(),
            text: "ada".into(),
            sequence: Some(2),
        }));
        assert!(
            calls
                .iter()
                .any(|r| matches!(r, Request::SetSqlMeta { .. }))
        );
        assert!(
            !calls.iter().any(|r| matches!(r, Request::Run { .. })),
            "Request::Run must not be dispatched when SetSqlMeta fails"
        );
        drop(notebook);
        done.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&sock_path);
        let _ = server.join();
    }

    #[test]
    fn sql_retry_after_failed_set_sql_meta_syncs_connection_before_running() {
        use std::{io::BufRead, os::unix::net::UnixListener, sync::atomic::AtomicUsize};

        let dir = tempfile::tempdir().unwrap();
        let session_id = "fedcba9876543210fedcba9876543210";
        let sock_path = dir.path().join(format!("{session_id}.sock"));
        let listener = UnixListener::bind(&sock_path).unwrap();

        fn send_json(stream: &mut UnixStream, value: &impl serde::Serialize) {
            let mut bytes = serde_json::to_vec(value).unwrap();
            bytes.push(b'\n');
            let _ = stream.write_all(&bytes);
            let _ = stream.flush();
        }

        let received = Arc::new(Mutex::new(Vec::<Request>::new()));
        let recorded = received.clone();
        let set_meta_attempts = Arc::new(AtomicUsize::new(0));
        let attempts_counter = set_meta_attempts.clone();
        let done = Arc::new(AtomicBool::new(false));
        let server_done = done.clone();
        let server = thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if server_done.load(Ordering::SeqCst) {
                    break;
                }
                let recorded = recorded.clone();
                let attempts = attempts_counter.clone();
                let stream_done = server_done.clone();
                thread::spawn(move || {
                    let mut reader = std::io::BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else {
                        return;
                    };
                    let Ok(req) = serde_json::from_value::<Request>(val["request"].clone()) else {
                        return;
                    };
                    match req {
                        Request::AttachAs { .. } => {
                            send_json(reader.get_mut(), &Reply::Ok);
                            while !stream_done.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::Subscribe { .. } => {
                            let projection = Projection {
                                cursor: Cursor {
                                    session: session_id.into(),
                                    sequence: 1,
                                },
                                state: SessionState {
                                    path: None,
                                    lifetime: Lifetime::Editor,
                                    python: PathBuf::new(),
                                    revision: 1,
                                    saved_revision: 1,
                                    active: None,
                                    pending: Vec::new(),
                                    pause: None,
                                    drafts: Vec::new(),
                                    recovered_drafts: Vec::new(),
                                    recovery_available: false,
                                    editor_count: 1,
                                    unknown_runs: Vec::new(),
                                    stdin_prompt: None,
                                    kernel_pid: None,
                                    kernel_rss_bytes: None,
                                    python_version: None,
                                    vars_generation: 0,
                                    backend: turbobook::colab::KernelBackend::Local,
                                    drive: None,
                                    draft_generation: 0,
                                    kernel_generation: 0,
                                    drive_sync_in_flight: false,
                                    drive_sync_operation_id: None,
                                    last_drive_pull_outcome: None,
                                },
                                cells: Vec::new(),
                                runs: Vec::new(),
                            };
                            send_json(
                                reader.get_mut(),
                                &StreamFrame::Projection(Box::new(projection)),
                            );
                            while !stream_done.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::Add {
                            kind,
                            source,
                            index,
                            run,
                        } => {
                            recorded.lock().unwrap().push(Request::Add {
                                kind,
                                source: source.clone(),
                                index,
                                run,
                            });
                            send_json(
                                reader.get_mut(),
                                &Reply::Cell(Cell {
                                    id: "sql-retry-1".into(),
                                    kind,
                                    source,
                                    revision: 1,
                                    outputs: Vec::new(),
                                    result_revision: None,
                                    result_actor: None,
                                    previous_session: false,
                                    exec_count: None,
                                    exec_ms: None,
                                    collapsed: false,
                                    output_collapsed: false,
                                    sql_connection: None,
                                    sql_into: None,
                                    cell_view: None,
                                }),
                            );
                        }
                        Request::SetSqlMeta {
                            id,
                            connection,
                            into,
                            expected_revision,
                        } => {
                            recorded.lock().unwrap().push(Request::SetSqlMeta {
                                id: id.clone(),
                                connection: connection.clone(),
                                into: into.clone(),
                                expected_revision,
                            });
                            let n = attempts.fetch_add(1, Ordering::SeqCst);
                            if n == 0 {
                                // First SetSqlMeta attempt fails transiently.
                                send_json(
                                    reader.get_mut(),
                                    &Reply::Error {
                                        code: "conflict".into(),
                                        message: "temporary SQL meta failure".into(),
                                        cause: None,
                                    },
                                );
                            } else {
                                // Second attempt succeeds and bumps cell revision to 2.
                                send_json(
                                    reader.get_mut(),
                                    &Reply::Cell(Cell {
                                        id,
                                        kind: CellKind::Sql,
                                        source: "SELECT 42".into(),
                                        revision: 2,
                                        outputs: Vec::new(),
                                        result_revision: None,
                                        result_actor: None,
                                        previous_session: false,
                                        exec_count: None,
                                        exec_ms: None,
                                        collapsed: false,
                                        output_collapsed: false,
                                        sql_connection: connection,
                                        sql_into: into,
                                        cell_view: None,
                                    }),
                                );
                            }
                        }
                        Request::Run {
                            cell,
                            revision,
                            request_id,
                        } => {
                            recorded.lock().unwrap().push(Request::Run {
                                cell: cell.clone(),
                                revision,
                                request_id,
                            });
                            send_json(
                                reader.get_mut(),
                                &Reply::Run(turbobook::protocol::Run {
                                    id: "run-sql-1".into(),
                                    cell: Some(cell),
                                    revision: Some(revision),
                                    source: "SELECT 42".into(),
                                    actor: "terminal".into(),
                                    started: false,
                                    outcome: None,
                                    outputs: Vec::new(),
                                    duration_ms: None,
                                }),
                            );
                        }
                        other => {
                            recorded.lock().unwrap().push(other);
                            send_json(reader.get_mut(), &Reply::Ok);
                        }
                    }
                });
            }
        });

        let test_client = Client::connect_in(dir.path().to_path_buf(), session_id).unwrap();
        let attachment = test_client.attach_as(ActorKind::Terminal).unwrap();
        let named = test_client.named(attachment.id().to_owned());
        let (stream, projection) = StreamReader::open(named.clone()).unwrap();
        let mut notebook = Notebook {
            client: named,
            attachment,
            stream,
            cursor: projection.cursor.clone(),
            state: projection.state.clone(),
            cells: Vec::new(),
            runs: HashMap::new(),
            run_order: Vec::new(),
            fetched_run_outputs: HashMap::new(),
            cell_previews: HashMap::new(),
            editor: Editor::new("SELECT 42", true),
            target: None,
            draft_kind: CellKind::Sql,
            insert_at: None,
            focus: Focus::Input,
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
            default_sql_connection: "warehouse".into(),
            pending_sql_connections: HashMap::new(),
        };

        // Attempt 1: New SQL cell Add succeeds (sql_connection: None), SetSqlMeta fails.
        let mut source = notebook.editor.source();
        assert!(
            notebook
                .submit_publish_requests(true, &mut source, None)
                .is_err()
        );
        assert_eq!(
            notebook.target.as_ref().map(|t| t.id.as_str()),
            Some("sql-retry-1")
        );
        assert_eq!(
            notebook
                .pending_sql_connections
                .get("sql-retry-1")
                .map(PendingSqlConnection::as_str),
            Some("warehouse")
        );
        assert_eq!(
            notebook.displayed_sql_connection(Some("sql-retry-1")),
            "warehouse"
        );
        assert!(
            !received
                .lock()
                .unwrap()
                .iter()
                .any(|r| matches!(r, Request::Run { .. })),
            "Run must not execute when initial SetSqlMeta fails"
        );

        // Attempt 2: Retry execution on the SAME cell (which now has an ID!).
        // Must retry SetSqlMeta for "warehouse" and ONLY THEN dispatch Run at revision 2.
        let mut retry_source = notebook.editor.source();
        let published = notebook
            .submit_publish_requests(true, &mut retry_source, None)
            .expect("retry publish should succeed");
        assert!(published.is_some());
        assert!(notebook.pending_sql_connections.is_empty());

        let calls = received.lock().unwrap().clone();
        assert_eq!(
            calls.len(),
            4,
            "expected Add, SetSqlMeta(fail), SetSqlMeta(ok), Run: {calls:?}"
        );
        assert!(matches!(calls[0], Request::Add { run: None, .. }));
        assert!(matches!(
            &calls[1],
            Request::SetSqlMeta {
                id,
                connection: Some(conn),
                ..
            } if id == "sql-retry-1" && conn == "warehouse"
        ));
        assert!(matches!(
            &calls[2],
            Request::SetSqlMeta {
                id,
                connection: Some(conn),
                ..
            } if id == "sql-retry-1" && conn == "warehouse"
        ));
        assert!(matches!(
            &calls[3],
            Request::Run {
                cell,
                revision: 2,
                ..
            } if cell == "sql-retry-1"
        ));

        drop(notebook);
        done.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&sock_path);
        let _ = server.join();
    }

    #[test]
    fn tui_range_execution_blocks_when_included_cell_has_pending_sql_connection() {
        use std::io::BufRead;
        use std::os::unix::net::UnixListener;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };

        fn send_json(stream: &mut UnixStream, value: &impl serde::Serialize) {
            let mut bytes = serde_json::to_vec(value).unwrap();
            bytes.push(b'\n');
            let _ = stream.write_all(&bytes);
            let _ = stream.flush();
        }

        let dir = tempfile::tempdir().unwrap();
        let session_id = "dddddddddddddddddddddddddddddddd".to_owned();
        let sock_path = dir.path().join(format!("{session_id}.sock"));
        let listener = UnixListener::bind(&sock_path).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let done_srv = done.clone();
        let sid_srv = session_id.clone();

        let make_cell = |id: &str, kind: CellKind| CellState {
            id: id.into(),
            kind,
            source: "SELECT 1".into(),
            revision: 1,
            outputs: turbobook::protocol::OutputRange {
                owner: turbobook::protocol::OutputOwner::Cell {
                    id: id.into(),
                    generation: 0,
                },
                count: 0,
            },
            result_revision: None,
            result_actor: None,
            previous_session: false,
            exec_count: None,
            exec_ms: None,
            collapsed: false,
            output_collapsed: false,
            sql_connection: None,
            sql_into: None,
            cell_view: None,
        };
        let initial_cells = vec![
            make_cell("c-top", CellKind::Code),
            make_cell("c-mid-sql", CellKind::Sql),
            make_cell("c-bot", CellKind::Code),
        ];
        let cells_srv = initial_cells.clone();
        let received = Arc::new(Mutex::new(Vec::<Request>::new()));
        let rec_srv = received.clone();

        let server = std::thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                if done_srv.load(Ordering::SeqCst) {
                    break;
                }
                let sid = sid_srv.clone();
                let recorded = rec_srv.clone();
                let cells_clone = cells_srv.clone();
                let stream_done = done_srv.clone();
                std::thread::spawn(move || {
                    let mut reader = std::io::BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else {
                        return;
                    };
                    let Ok(req) = serde_json::from_value::<Request>(val["request"].clone()) else {
                        return;
                    };
                    match req {
                        Request::AttachAs { .. } => {
                            send_json(reader.get_mut(), &Reply::Ok);
                            while !stream_done.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::Subscribe { .. } => {
                            let proj = StreamFrame::Projection(Box::new(Projection {
                                cursor: Cursor {
                                    session: sid,
                                    sequence: 1,
                                },
                                state: SessionState {
                                    path: None,
                                    lifetime: Lifetime::Editor,
                                    python: PathBuf::from("/usr/bin/python3"),
                                    revision: 1,
                                    saved_revision: 1,
                                    active: None,
                                    pending: Vec::new(),
                                    pause: None,
                                    drafts: Vec::new(),
                                    editor_count: 1,
                                    recovery_available: false,
                                    recovered_drafts: Vec::new(),
                                    unknown_runs: Vec::new(),
                                    stdin_prompt: None,
                                    kernel_pid: None,
                                    kernel_rss_bytes: None,
                                    python_version: None,
                                    vars_generation: 0,
                                    backend: turbobook::colab::KernelBackend::Local,
                                    drive: None,
                                    draft_generation: 0,
                                    kernel_generation: 0,
                                    drive_sync_in_flight: false,
                                    drive_sync_operation_id: None,
                                    last_drive_pull_outcome: None,
                                },
                                cells: cells_clone,
                                runs: Vec::new(),
                            }));
                            send_json(reader.get_mut(), &proj);
                            while !stream_done.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        other => {
                            recorded.lock().unwrap().push(other);
                            send_json(reader.get_mut(), &Reply::Ok);
                        }
                    }
                });
            }
        });

        let test_client = Client::connect_in(dir.path().to_path_buf(), &session_id).unwrap();
        let attachment = test_client.attach_as(ActorKind::Terminal).unwrap();
        let named = test_client.named(attachment.id().to_owned());
        let (stream, projection) = StreamReader::open(named.clone()).unwrap();
        let notebook = Notebook {
            client: named,
            attachment,
            stream,
            cursor: projection.cursor.clone(),
            state: projection.state.clone(),
            cells: initial_cells,
            runs: HashMap::new(),
            run_order: Vec::new(),
            fetched_run_outputs: HashMap::new(),
            cell_previews: HashMap::new(),
            editor: Editor::new("", true),
            target: None,
            draft_kind: CellKind::Code,
            insert_at: None,
            focus: Focus::Cells {
                id: Some("c-top".into()),
                deleting: false,
            },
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
            default_sql_connection: "warehouse".into(),
            pending_sql_connections: HashMap::from([(
                "c-mid-sql".to_owned(),
                PendingSqlConnection::new("warehouse", 1),
            )]),
        };

        // Run All MUST be blocked while `c-mid-sql` has a pending connection.
        assert!(
            notebook
                .check_range_sql_connections(RunScope::All, None)
                .is_err()
        );
        // Run Below from `c-top` or `c-mid-sql` includes `c-mid-sql` -> MUST be blocked.
        assert!(
            notebook
                .check_range_sql_connections(RunScope::Below, Some("c-top"))
                .is_err()
        );
        assert!(
            notebook
                .check_range_sql_connections(RunScope::Below, Some("c-mid-sql"))
                .is_err()
        );
        // Run Above from `c-bot` includes `c-mid-sql` -> MUST be blocked.
        assert!(
            notebook
                .check_range_sql_connections(RunScope::Above, Some("c-bot"))
                .is_err()
        );
        // Ranges excluding `c-mid-sql` are allowed AND carry exact validated `(cell_id, revision)`
        // lists for server-side TOCTOU verification!
        let above_req = notebook
            .build_checked_run_range_request(
                RunScope::Above,
                Some("c-mid-sql".into()),
                "req-a".into(),
            )
            .unwrap();
        assert_eq!(
            above_req,
            Request::RunRange {
                scope: RunScope::Above,
                cell: Some("c-mid-sql".into()),
                request_id: "req-a".into(),
                expected_cells: Some(vec![("c-top".into(), 1)]),
            }
        );
        let below_req = notebook
            .build_checked_run_range_request(RunScope::Below, Some("c-bot".into()), "req-b".into())
            .unwrap();
        assert_eq!(
            below_req,
            Request::RunRange {
                scope: RunScope::Below,
                cell: Some("c-bot".into()),
                request_id: "req-b".into(),
                expected_cells: Some(vec![("c-bot".into(), 1)]),
            }
        );
        // Unknown anchor must be rejected rather than bypassing validation.
        assert!(
            notebook
                .check_range_sql_connections(RunScope::Above, Some("missing-cell"))
                .is_err()
        );
        assert!(
            received.lock().unwrap().is_empty(),
            "blocked range checks must not dispatch RunRange"
        );

        drop(notebook);
        done.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&sock_path);
        let _ = server.join();
    }

    #[test]
    fn tui_sql_retry_passes_expected_revision_and_rejects_concurrent_edit_or_kind_change() {
        use std::io::BufRead;
        use std::os::unix::net::UnixListener;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };

        fn send_json(stream: &mut UnixStream, value: &impl serde::Serialize) {
            let mut bytes = serde_json::to_vec(value).unwrap();
            bytes.push(b'\n');
            let _ = stream.write_all(&bytes);
            let _ = stream.flush();
        }

        let dir = tempfile::tempdir().unwrap();
        let session_id = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_owned();
        let sock_path = dir.path().join(format!("{session_id}.sock"));
        let listener = UnixListener::bind(&sock_path).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let done_srv = done.clone();
        let sid_srv = session_id.clone();
        let received = Arc::new(Mutex::new(Vec::<Request>::new()));
        let rec_srv = received.clone();
        let server_kind = Arc::new(Mutex::new(CellKind::Sql));
        let kind_srv = server_kind.clone();

        let server = std::thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                if done_srv.load(Ordering::SeqCst) {
                    break;
                }
                let sid = sid_srv.clone();
                let recorded = rec_srv.clone();
                let skind = kind_srv.clone();
                let stream_done = done_srv.clone();
                std::thread::spawn(move || {
                    let mut reader = std::io::BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else {
                        return;
                    };
                    let Ok(req) = serde_json::from_value::<Request>(val["request"].clone()) else {
                        return;
                    };
                    match req {
                        Request::AttachAs { .. } => {
                            send_json(reader.get_mut(), &Reply::Ok);
                            while !stream_done.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::Subscribe { .. } => {
                            let proj = StreamFrame::Projection(Box::new(Projection {
                                cursor: Cursor {
                                    session: sid,
                                    sequence: 1,
                                },
                                state: SessionState {
                                    path: None,
                                    lifetime: Lifetime::Editor,
                                    python: PathBuf::from("/usr/bin/python3"),
                                    revision: 1,
                                    saved_revision: 1,
                                    active: None,
                                    pending: Vec::new(),
                                    pause: None,
                                    drafts: Vec::new(),
                                    editor_count: 1,
                                    recovery_available: false,
                                    recovered_drafts: Vec::new(),
                                    unknown_runs: Vec::new(),
                                    stdin_prompt: None,
                                    kernel_pid: None,
                                    kernel_rss_bytes: None,
                                    python_version: None,
                                    vars_generation: 0,
                                    backend: turbobook::colab::KernelBackend::Local,
                                    drive: None,
                                    draft_generation: 0,
                                    kernel_generation: 0,
                                    drive_sync_in_flight: false,
                                    drive_sync_operation_id: None,
                                    last_drive_pull_outcome: None,
                                },
                                cells: Vec::new(),
                                runs: Vec::new(),
                            }));
                            send_json(reader.get_mut(), &proj);
                            while !stream_done.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::SetSqlMeta {
                            id,
                            connection,
                            into,
                            expected_revision,
                        } => {
                            recorded.lock().unwrap().push(Request::SetSqlMeta {
                                id,
                                connection,
                                into,
                                expected_revision,
                            });
                            // Simulate concurrent edit advancing revision to 2 -> CellChanged!
                            send_json(
                                reader.get_mut(),
                                &Reply::Error {
                                    code: "conflict".into(),
                                    message: "cell revision is 2, expected 1".into(),
                                    cause: Some(ErrorCause::CellChanged),
                                },
                            );
                        }
                        Request::GetCell { id } => {
                            let kind = *skind.lock().unwrap();
                            send_json(
                                reader.get_mut(),
                                &Reply::Cell(Cell {
                                    id,
                                    kind,
                                    source: "DROP TABLE prod".into(),
                                    revision: 2,
                                    outputs: Vec::new(),
                                    result_revision: None,
                                    result_actor: None,
                                    previous_session: false,
                                    exec_count: None,
                                    exec_ms: None,
                                    collapsed: false,
                                    output_collapsed: false,
                                    sql_connection: None,
                                    sql_into: None,
                                    cell_view: None,
                                }),
                            );
                        }
                        other => {
                            recorded.lock().unwrap().push(other);
                            send_json(reader.get_mut(), &Reply::Ok);
                        }
                    }
                });
            }
        });

        let test_client = Client::connect_in(dir.path().to_path_buf(), &session_id).unwrap();
        let attachment = test_client.attach_as(ActorKind::Terminal).unwrap();
        let named = test_client.named(attachment.id().to_owned());
        let (stream, projection) = StreamReader::open(named.clone()).unwrap();
        let mut notebook = Notebook {
            client: named,
            attachment,
            stream,
            cursor: projection.cursor.clone(),
            state: projection.state.clone(),
            cells: Vec::new(),
            runs: HashMap::new(),
            run_order: Vec::new(),
            fetched_run_outputs: HashMap::new(),
            cell_previews: HashMap::new(),
            editor: Editor::new("SELECT 1", true),
            target: Some(Target {
                id: "sql-toctou-1".into(),
                revision: 1,
                kind: CellKind::Sql,
                base: "SELECT 1".into(),
                sql_connection: None,
                sql_into: None,
            }),
            draft_kind: CellKind::Sql,
            insert_at: None,
            focus: Focus::Input,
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
            default_sql_connection: "warehouse".into(),
            pending_sql_connections: HashMap::from([(
                "sql-toctou-1".to_owned(),
                PendingSqlConnection::new("warehouse", 1),
            )]),
        };

        // Case 1: Another editor modified SQL source -> SetSqlMeta passes expected_revision=Some(1),
        // receives CellChanged, rejects WITHOUT executing Run, and keeps pending connection.
        let mut source = "SELECT 1".to_owned();
        let err = notebook
            .submit_publish_requests(true, &mut source, None)
            .unwrap_err();
        assert!(
            err.to_string().contains("changed in another editor"),
            "{err:#}"
        );
        assert!(
            notebook
                .pending_sql_connections
                .contains_key("sql-toctou-1")
        );
        {
            let calls = received.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert!(matches!(
                &calls[0],
                Request::SetSqlMeta {
                    id,
                    expected_revision: Some(1),
                    ..
                } if id == "sql-toctou-1"
            ));
            assert!(!calls.iter().any(|r| matches!(r, Request::Run { .. })));
        }

        // Case 2: Another editor converted the cell to Python -> retry rejects without Run AND
        // clears stale pending SQL connection.
        *server_kind.lock().unwrap() = CellKind::Code;
        notebook.target = Some(Target {
            id: "sql-toctou-1".into(),
            revision: 1,
            kind: CellKind::Sql,
            base: "SELECT 1".into(),
            sql_connection: None,
            sql_into: None,
        });
        let mut source2 = "SELECT 1".to_owned();
        let err2 = notebook
            .submit_publish_requests(true, &mut source2, None)
            .unwrap_err();
        assert!(
            err2.to_string().contains("changed in another editor"),
            "{err2:#}"
        );
        assert!(
            !notebook
                .pending_sql_connections
                .contains_key("sql-toctou-1"),
            "converted non-SQL cell must clear stale pending SQL connection"
        );
        assert!(
            !received
                .lock()
                .unwrap()
                .iter()
                .any(|r| matches!(r, Request::Run { .. })),
            "Run must NEVER be dispatched after TOCTOU CellChanged"
        );

        drop(notebook);
        done.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&sock_path);
        let _ = server.join();
    }

    #[test]
    fn tui_sql_retry_preserves_edit_base_and_blocks_second_retry_without_overwrite_or_auto_exec() {
        use std::io::BufRead;
        use std::os::unix::net::UnixListener;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };

        fn send_json(stream: &mut UnixStream, value: &impl serde::Serialize) {
            let mut bytes = serde_json::to_vec(value).unwrap();
            bytes.push(b'\n');
            let _ = stream.write_all(&bytes);
            let _ = stream.flush();
        }

        let dir = tempfile::tempdir().unwrap();
        let session_id = "ffffffffffffffffffffffffffffffff".to_owned();
        let sock_path = dir.path().join(format!("{session_id}.sock"));
        let listener = UnixListener::bind(&sock_path).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let done_srv = done.clone();
        let sid_srv = session_id.clone();
        let received = Arc::new(Mutex::new(Vec::<Request>::new()));
        let rec_srv = received.clone();

        let server = std::thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                if done_srv.load(Ordering::SeqCst) {
                    break;
                }
                let sid = sid_srv.clone();
                let recorded = rec_srv.clone();
                let stream_done = done_srv.clone();
                std::thread::spawn(move || {
                    let mut reader = std::io::BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else {
                        return;
                    };
                    let Ok(req) = serde_json::from_value::<Request>(val["request"].clone()) else {
                        return;
                    };
                    match req {
                        Request::AttachAs { .. } => {
                            send_json(reader.get_mut(), &Reply::Ok);
                            while !stream_done.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::Subscribe { .. } => {
                            let proj = StreamFrame::Projection(Box::new(Projection {
                                cursor: Cursor {
                                    session: sid,
                                    sequence: 1,
                                },
                                state: SessionState {
                                    path: None,
                                    lifetime: Lifetime::Editor,
                                    python: PathBuf::from("/usr/bin/python3"),
                                    revision: 1,
                                    saved_revision: 1,
                                    active: None,
                                    pending: Vec::new(),
                                    pause: None,
                                    drafts: Vec::new(),
                                    editor_count: 1,
                                    recovery_available: false,
                                    recovered_drafts: Vec::new(),
                                    unknown_runs: Vec::new(),
                                    stdin_prompt: None,
                                    kernel_pid: None,
                                    kernel_rss_bytes: None,
                                    python_version: None,
                                    vars_generation: 0,
                                    backend: turbobook::colab::KernelBackend::Local,
                                    drive: None,
                                    draft_generation: 0,
                                    kernel_generation: 0,
                                    drive_sync_in_flight: false,
                                    drive_sync_operation_id: None,
                                    last_drive_pull_outcome: None,
                                },
                                cells: Vec::new(),
                                runs: Vec::new(),
                            }));
                            send_json(reader.get_mut(), &proj);
                            while !stream_done.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::SetSqlMeta {
                            id,
                            connection,
                            into,
                            expected_revision,
                        } => {
                            recorded.lock().unwrap().push(Request::SetSqlMeta {
                                id,
                                connection,
                                into,
                                expected_revision,
                            });
                            send_json(
                                reader.get_mut(),
                                &Reply::Error {
                                    code: "conflict".into(),
                                    message: "cell revision is 2, expected 1".into(),
                                    cause: Some(ErrorCause::CellChanged),
                                },
                            );
                        }
                        Request::GetCell { id } => {
                            send_json(
                                reader.get_mut(),
                                &Reply::Cell(Cell {
                                    id,
                                    kind: CellKind::Sql,
                                    source: "SELECT 2".into(),
                                    revision: 2,
                                    outputs: Vec::new(),
                                    result_revision: None,
                                    result_actor: None,
                                    previous_session: false,
                                    exec_count: None,
                                    exec_ms: None,
                                    collapsed: false,
                                    output_collapsed: false,
                                    sql_connection: None,
                                    sql_into: None,
                                    cell_view: None,
                                }),
                            );
                        }
                        other => {
                            recorded.lock().unwrap().push(other);
                            send_json(reader.get_mut(), &Reply::Ok);
                        }
                    }
                });
            }
        });

        let make_cell_state = |rev: u64, kind: CellKind, source: &str| CellState {
            id: "sql-cell-retry".into(),
            kind,
            source: source.into(),
            revision: rev,
            outputs: OutputRange {
                owner: turbobook::protocol::OutputOwner::Cell {
                    id: "sql-cell-retry".into(),
                    generation: 1,
                },
                count: 0,
            },
            result_revision: None,
            result_actor: None,
            previous_session: false,
            exec_count: None,
            exec_ms: None,
            collapsed: false,
            output_collapsed: false,
            sql_connection: None,
            sql_into: None,
            cell_view: None,
        };

        let test_client = Client::connect_in(dir.path().to_path_buf(), &session_id).unwrap();
        let attachment = test_client.attach_as(ActorKind::Terminal).unwrap();
        let named = test_client.named(attachment.id().to_owned());
        let (stream, projection) = StreamReader::open(named.clone()).unwrap();
        let mut notebook = Notebook {
            client: named,
            attachment,
            stream,
            cursor: projection.cursor.clone(),
            state: projection.state.clone(),
            cells: vec![make_cell_state(1, CellKind::Sql, "SELECT 1")],
            runs: HashMap::new(),
            run_order: Vec::new(),
            fetched_run_outputs: HashMap::new(),
            cell_previews: HashMap::new(),
            editor: Editor::new("SELECT 1", true),
            target: Some(Target {
                id: "sql-cell-retry".into(),
                revision: 1,
                kind: CellKind::Sql,
                base: "SELECT 1".into(),
                sql_connection: None,
                sql_into: None,
            }),
            draft_kind: CellKind::Sql,
            insert_at: None,
            focus: Focus::Input,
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
            default_sql_connection: "warehouse".into(),
            pending_sql_connections: HashMap::from([(
                "sql-cell-retry".to_owned(),
                PendingSqlConnection::new("warehouse", 1),
            )]),
        };

        // Attempt 1 (full publish path before stream catches up): SetSqlMeta fails with CellChanged.
        let err1 = notebook.prepare_and_submit_publish(true, None).unwrap_err();
        assert!(
            err1.to_string().contains("changed in another editor"),
            "{err1:#}"
        );
        // Original edit base MUST be preserved (NOT replaced with rev 2 / SELECT 2!), while
        // `self.conflict` records the concurrent server version for explicit resolution.
        let target_after = notebook.target.as_ref().expect("target preserved");
        assert_eq!(target_after.revision, 1);
        assert_eq!(target_after.base, "SELECT 1");
        assert_eq!(target_after.kind, CellKind::Sql);
        assert_eq!(notebook.editor.source(), "SELECT 1");
        let conflict = notebook.conflict.as_ref().expect("conflict recorded");
        assert_eq!(conflict.revision, 2);
        assert_eq!(conflict.base, "SELECT 2");

        // Stream delivers the other editor's rev 2 ("SELECT 2") into `self.cells`.
        notebook.cells[0] = make_cell_state(2, CellKind::Sql, "SELECT 2");

        // Attempt 2 (second retry with run=true AND run=false): MUST refuse via explicit conflict
        // without overwriting server "SELECT 2" with "SELECT 1" AND without auto-adopting/executing "SELECT 2"!
        for run in [true, false] {
            let err2 = notebook.prepare_and_submit_publish(run, None).unwrap_err();
            assert!(
                err2.to_string().contains(":ours") && err2.to_string().contains(":theirs"),
                "expected explicit conflict resolution prompt for run={run}: {err2:#}"
            );
            assert_eq!(notebook.editor.source(), "SELECT 1");
            assert_eq!(notebook.target.as_ref().unwrap().revision, 1);
            assert_eq!(notebook.target.as_ref().unwrap().base, "SELECT 1");
        }
        {
            let calls = received.lock().unwrap();
            assert_eq!(
                calls.len(),
                1,
                "second retry must NOT send Edit, SetSqlMeta, or Run: {calls:?}"
            );
            assert!(matches!(
                calls[0],
                Request::SetSqlMeta {
                    expected_revision: Some(1),
                    ..
                }
            ));
        }

        // Case 3: Kind divergence (Sql -> Code) with non-overlapping local edit MUST be checked
        // BEFORE automatic merging!
        notebook.editor = Editor::new("SELECT 1\n-- local comment", true);
        notebook.pending_sql_connections.clear();
        notebook.cells[0] = make_cell_state(2, CellKind::Code, "SELECT 1");
        let err3 = notebook
            .prepare_and_submit_publish(false, None)
            .unwrap_err();
        assert!(
            err3.to_string().contains("Cell type changed"),
            "kind divergence must fail before auto-merge: {err3:#}"
        );
        assert_eq!(notebook.target.as_ref().unwrap().kind, CellKind::Sql);
        assert_eq!(notebook.conflict.as_ref().unwrap().kind, CellKind::Code);
        assert_eq!(
            received.lock().unwrap().len(),
            1,
            "kind divergence must not send any edit or run request"
        );

        drop(notebook);
        done.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&sock_path);
        let _ = server.join();
    }

    #[test]
    fn repeated_direct_connect_sql_uses_edit_base_and_refuses_conflict_without_overwriting_other_editor()
     {
        use std::io::BufRead;
        use std::os::unix::net::UnixListener;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };

        fn send_json(stream: &mut UnixStream, value: &impl serde::Serialize) {
            let mut bytes = serde_json::to_vec(value).unwrap();
            bytes.push(b'\n');
            let _ = stream.write_all(&bytes);
            let _ = stream.flush();
        }

        let dir = tempfile::tempdir().unwrap();
        let session_id = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_owned();
        let sock_path = dir.path().join(format!("{session_id}.sock"));
        let listener = UnixListener::bind(&sock_path).unwrap();
        let received = Arc::new(Mutex::new(Vec::<Request>::new()));
        let server_received = received.clone();
        let done = Arc::new(AtomicBool::new(false));
        let server_done = done.clone();
        let sid_srv = session_id.clone();
        let mismatch_reply = Arc::new(AtomicBool::new(false));
        let server_mismatch = mismatch_reply.clone();

        let server = std::thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                if server_done.load(Ordering::SeqCst) {
                    break;
                }
                let sid = sid_srv.clone();
                let recorded = server_received.clone();
                let stream_done = server_done.clone();
                let mismatch = server_mismatch.clone();
                std::thread::spawn(move || {
                    let mut reader = std::io::BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else {
                        return;
                    };
                    let Ok(req) = serde_json::from_value::<Request>(val["request"].clone()) else {
                        return;
                    };
                    match req {
                        Request::AttachAs { .. } => {
                            send_json(reader.get_mut(), &Reply::Ok);
                            while !stream_done.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::Subscribe { .. } => {
                            let proj = StreamFrame::Projection(Box::new(Projection {
                                cursor: Cursor {
                                    session: sid,
                                    sequence: 1,
                                },
                                state: SessionState {
                                    path: None,
                                    lifetime: Lifetime::Editor,
                                    python: PathBuf::from("/usr/bin/python3"),
                                    revision: 1,
                                    saved_revision: 1,
                                    active: None,
                                    pending: Vec::new(),
                                    pause: None,
                                    drafts: Vec::new(),
                                    editor_count: 1,
                                    recovery_available: false,
                                    recovered_drafts: Vec::new(),
                                    unknown_runs: Vec::new(),
                                    stdin_prompt: None,
                                    kernel_pid: None,
                                    kernel_rss_bytes: None,
                                    python_version: None,
                                    vars_generation: 0,
                                    backend: turbobook::colab::KernelBackend::Local,
                                    drive: None,
                                    draft_generation: 0,
                                    kernel_generation: 0,
                                    drive_sync_in_flight: false,
                                    drive_sync_operation_id: None,
                                    last_drive_pull_outcome: None,
                                },
                                cells: Vec::new(),
                                runs: Vec::new(),
                            }));
                            send_json(reader.get_mut(), &proj);
                            while !stream_done.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::Connections => {
                            recorded.lock().unwrap().push(Request::Connections);
                            send_json(
                                reader.get_mut(),
                                &Reply::Connections(vec![
                                    turbobook::protocol::ConnectionSummary {
                                        name: "local".into(),
                                        kind: turbobook::connections::ConnectionKind::Duckdb,
                                        detail: "in-memory".into(),
                                    },
                                    turbobook::protocol::ConnectionSummary {
                                        name: "warehouse".into(),
                                        kind: turbobook::connections::ConnectionKind::Postgres,
                                        detail: "warehouse".into(),
                                    },
                                ]),
                            );
                        }
                        Request::SetSqlMeta {
                            id,
                            expected_revision,
                            connection,
                            into,
                        } => {
                            recorded.lock().unwrap().push(Request::SetSqlMeta {
                                id: id.clone(),
                                expected_revision,
                                connection: connection.clone(),
                                into,
                            });
                            let reply = if mismatch.load(Ordering::SeqCst) {
                                Reply::Cell(Cell {
                                    id,
                                    kind: CellKind::Sql,
                                    source: "SELECT 999".into(),
                                    revision: 9,
                                    outputs: Vec::new(),
                                    result_revision: None,
                                    result_actor: None,
                                    previous_session: false,
                                    exec_count: None,
                                    exec_ms: None,
                                    collapsed: false,
                                    output_collapsed: false,
                                    sql_connection: connection,
                                    sql_into: None,
                                    cell_view: None,
                                })
                            } else if expected_revision == Some(1) {
                                Reply::Error {
                                    code: "conflict".into(),
                                    message: "cell revision is 2, expected 1".into(),
                                    cause: Some(ErrorCause::CellChanged),
                                }
                            } else {
                                // If client ever passed rev 2, server would accept and bump to rev 3!
                                Reply::Cell(Cell {
                                    id,
                                    kind: CellKind::Sql,
                                    source: "SELECT 2".into(),
                                    revision: 3,
                                    outputs: Vec::new(),
                                    result_revision: None,
                                    result_actor: None,
                                    previous_session: false,
                                    exec_count: None,
                                    exec_ms: None,
                                    collapsed: false,
                                    output_collapsed: false,
                                    sql_connection: connection,
                                    sql_into: None,
                                    cell_view: None,
                                })
                            };
                            send_json(reader.get_mut(), &reply);
                        }
                        Request::GetCell { id } => {
                            send_json(
                                reader.get_mut(),
                                &Reply::Cell(Cell {
                                    id,
                                    kind: CellKind::Sql,
                                    source: "SELECT 2".into(),
                                    revision: 2,
                                    outputs: Vec::new(),
                                    result_revision: None,
                                    result_actor: None,
                                    previous_session: false,
                                    exec_count: None,
                                    exec_ms: None,
                                    collapsed: false,
                                    output_collapsed: false,
                                    sql_connection: None,
                                    sql_into: None,
                                    cell_view: None,
                                }),
                            );
                        }
                        other => {
                            recorded.lock().unwrap().push(other);
                            send_json(reader.get_mut(), &Reply::Ok);
                        }
                    }
                });
            }
        });

        let make_cell_state = |rev: u64, kind: CellKind, src: &str| CellState {
            id: "sql-connect-1".into(),
            kind,
            source: src.into(),
            revision: rev,
            outputs: OutputRange {
                owner: turbobook::protocol::OutputOwner::Cell {
                    id: "sql-connect-1".into(),
                    generation: 1,
                },
                count: 0,
            },
            result_revision: None,
            result_actor: None,
            previous_session: false,
            exec_count: None,
            exec_ms: None,
            collapsed: false,
            output_collapsed: false,
            sql_connection: None,
            sql_into: None,
            cell_view: None,
        };

        let test_client = Client::connect_in(dir.path().to_path_buf(), &session_id).unwrap();
        let attachment = test_client.attach_as(ActorKind::Terminal).unwrap();
        let named = test_client.named(attachment.id().to_owned());
        let (stream, projection) = StreamReader::open(named.clone()).unwrap();
        let mut notebook = Notebook {
            client: named,
            attachment,
            stream,
            cursor: projection.cursor.clone(),
            state: projection.state.clone(),
            cells: vec![make_cell_state(1, CellKind::Sql, "SELECT 1")],
            runs: HashMap::new(),
            run_order: Vec::new(),
            fetched_run_outputs: HashMap::new(),
            cell_previews: HashMap::new(),
            editor: Editor::new("SELECT 1", true),
            target: Some(Target {
                id: "sql-connect-1".into(),
                revision: 1,
                kind: CellKind::Sql,
                base: "SELECT 1".into(),
                sql_connection: None,
                sql_into: None,
            }),
            draft_kind: CellKind::Sql,
            insert_at: None,
            focus: Focus::Input,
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

        // Step 1: First `:connect warehouse` hits rev-1 conflict (other editor saved rev 2 `SELECT 2`).
        let err1 = notebook.connect_sql_apply("warehouse", None).unwrap_err();
        assert!(
            err1.to_string().contains("changed in another editor"),
            "{err1:#}"
        );
        assert_eq!(notebook.target.as_ref().unwrap().revision, 1);
        assert_eq!(notebook.target.as_ref().unwrap().base, "SELECT 1");
        assert_eq!(notebook.conflict.as_ref().unwrap().revision, 2);
        assert_eq!(notebook.conflict.as_ref().unwrap().base, "SELECT 2");

        // Step 2: Stream delivers the other editor's rev 2 `SELECT 2` into `self.cells`.
        notebook.cells[0] = make_cell_state(2, CellKind::Sql, "SELECT 2");

        // Step 3: Repeating direct `:connect warehouse` MUST refuse while conflict exists
        // and MUST NOT send SetSqlMeta with rev 2 or overwrite `self.target` with rev 3 + SELECT 2!
        let err2 = notebook.connect_sql_apply("warehouse", None).unwrap_err();
        assert!(
            err2.to_string().contains("changed in another editor"),
            "{err2:#}"
        );
        assert_eq!(notebook.target.as_ref().unwrap().revision, 1);
        assert_eq!(notebook.target.as_ref().unwrap().base, "SELECT 1");
        assert_eq!(notebook.editor.source(), "SELECT 1");

        // Step 4: Next Ctrl+Enter (`prepare_and_submit_publish(true, None)`) MUST refuse with
        // explicit conflict and MUST NOT overwrite `SELECT 2` with `SELECT 1`!
        let err3 = notebook.prepare_and_submit_publish(true, None).unwrap_err();
        assert!(
            err3.to_string().contains(":ours") && err3.to_string().contains(":theirs"),
            "{err3:#}"
        );
        assert_eq!(notebook.target.as_ref().unwrap().revision, 1);
        assert_eq!(notebook.target.as_ref().unwrap().base, "SELECT 1");

        // Step 5: Even if `self.conflict` was NOT previously populated when stream updated live
        // cell to `SELECT 2` (or changed cell kind to Code), `:connect warehouse` MUST still refuse!
        notebook.conflict = None;
        let err4 = notebook.connect_sql_apply("warehouse", None).unwrap_err();
        assert!(
            err4.to_string().contains("changed in another editor"),
            "{err4:#}"
        );
        assert_eq!(notebook.target.as_ref().unwrap().revision, 1);
        assert_eq!(notebook.conflict.as_ref().unwrap().base, "SELECT 2");

        notebook.conflict = None;
        notebook.cells[0] = make_cell_state(2, CellKind::Code, "SELECT 1");
        let err5 = notebook.connect_sql_apply("warehouse", None).unwrap_err();
        assert!(
            err5.to_string().contains("changed in another editor"),
            "{err5:#}"
        );
        assert_eq!(notebook.target.as_ref().unwrap().kind, CellKind::Sql);
        assert_eq!(notebook.conflict.as_ref().unwrap().kind, CellKind::Code);

        // Verify NO SetSqlMeta with rev 2 and NO Edit request were ever sent!
        {
            let calls = received.lock().unwrap();
            let set_sql_calls: Vec<_> = calls
                .iter()
                .filter(|r| matches!(r, Request::SetSqlMeta { .. }))
                .collect();
            assert_eq!(
                set_sql_calls.len(),
                1,
                "expected only 1 SetSqlMeta call: {calls:?}"
            );
            assert!(matches!(
                set_sql_calls[0],
                Request::SetSqlMeta {
                    expected_revision: Some(1),
                    ..
                }
            ));
            assert!(
                !calls.iter().any(|r| matches!(r, Request::Edit { .. })),
                "must NEVER send Edit overwriting other editor's source: {calls:?}"
            );
        }

        // Step 6: Even if server returned Ok(Reply::Cell) with mismatched source, edit base is NOT replaced!
        notebook.conflict = None;
        notebook.cells[0] = make_cell_state(1, CellKind::Sql, "SELECT 1");
        mismatch_reply.store(true, Ordering::SeqCst);
        let err6 = notebook.connect_sql_apply("warehouse", None).unwrap_err();
        assert!(
            err6.to_string().contains("changed in another editor"),
            "{err6:#}"
        );
        assert_eq!(notebook.target.as_ref().unwrap().revision, 1);
        assert_eq!(notebook.target.as_ref().unwrap().base, "SELECT 1");
        assert_eq!(notebook.conflict.as_ref().unwrap().base, "SELECT 999");

        drop(notebook);
        done.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&sock_path);
        let _ = server.join();
    }

    #[test]
    fn second_save_after_sql_connect_retry_preserves_concurrent_sql_cell_merge() {
        use std::io::BufRead;
        use std::os::unix::net::UnixListener;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };

        fn send_json(stream: &mut UnixStream, value: &impl serde::Serialize) {
            let mut bytes = serde_json::to_vec(value).unwrap();
            bytes.push(b'\n');
            let _ = stream.write_all(&bytes);
            let _ = stream.flush();
        }

        let make_session_state = |rev: u64| SessionState {
            path: None,
            lifetime: Lifetime::Editor,
            python: PathBuf::from("/usr/bin/python3"),
            revision: rev,
            saved_revision: 0,
            active: None,
            pending: Vec::new(),
            pause: None,
            drafts: Vec::new(),
            editor_count: 2,
            recovery_available: false,
            recovered_drafts: Vec::new(),
            unknown_runs: Vec::new(),
            stdin_prompt: None,
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            backend: turbobook::colab::KernelBackend::Local,
            drive: None,
            draft_generation: 0,
            kernel_generation: 0,
            drive_sync_in_flight: false,
            drive_sync_operation_id: None,
            last_drive_pull_outcome: None,
        };

        let make_sql_state = |id: &str, rev: u64, source: &str, conn: Option<&str>| CellState {
            id: id.into(),
            kind: CellKind::Sql,
            source: source.into(),
            revision: rev,
            outputs: OutputRange {
                owner: turbobook::protocol::OutputOwner::Cell {
                    id: id.into(),
                    generation: rev,
                },
                count: 0,
            },
            result_revision: None,
            result_actor: None,
            previous_session: false,
            exec_count: None,
            exec_ms: None,
            collapsed: false,
            output_collapsed: false,
            sql_connection: conn.map(str::to_owned),
            sql_into: None,
            cell_view: None,
        };

        let dir = tempfile::tempdir().unwrap();
        let session_id = "ffffffffffffffffffffffffffffffff".to_owned();
        let sock_path = dir.path().join(format!("{session_id}.sock"));
        let listener = UnixListener::bind(&sock_path).unwrap();
        let received = Arc::new(Mutex::new(Vec::<Request>::new()));
        let server_received = received.clone();
        let done = Arc::new(AtomicBool::new(false));
        let server_done = done.clone();
        let sid_srv = session_id.clone();
        let (push_merged_tx, push_merged_rx) = std::sync::mpsc::channel::<StreamFrame>();
        let push_merged_rx = Arc::new(Mutex::new(Some(push_merged_rx)));
        let push_merged_tx = Arc::new(Mutex::new(push_merged_tx));

        let server = std::thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                if server_done.load(Ordering::SeqCst) {
                    break;
                }
                let sid = sid_srv.clone();
                let recorded = server_received.clone();
                let stream_done = server_done.clone();
                let merged_rx_slot = push_merged_rx.clone();
                let merged_tx = push_merged_tx.clone();
                std::thread::spawn(move || {
                    let mut reader = std::io::BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else {
                        return;
                    };
                    let Ok(req) = serde_json::from_value::<Request>(val["request"].clone()) else {
                        return;
                    };
                    match req {
                        Request::AttachAs { .. } => {
                            send_json(reader.get_mut(), &Reply::Ok);
                            while !stream_done.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::Subscribe { .. } => {
                            let initial_proj = StreamFrame::Projection(Box::new(Projection {
                                cursor: Cursor {
                                    session: sid,
                                    sequence: 1,
                                },
                                state: make_session_state(1),
                                cells: vec![
                                    make_sql_state("sql-c", 1, "SELECT 1;", None),
                                    make_sql_state("sql-d", 1, "SELECT 2;", None),
                                ],
                                runs: Vec::new(),
                            }));
                            send_json(reader.get_mut(), &initial_proj);
                            let rx = merged_rx_slot.lock().unwrap().take();
                            if let Some(rx) = rx {
                                while !stream_done.load(Ordering::SeqCst) {
                                    if let Ok(frame) = rx.recv_timeout(Duration::from_millis(10)) {
                                        send_json(reader.get_mut(), &frame);
                                    }
                                }
                            }
                        }
                        Request::SetSqlMeta {
                            id,
                            connection,
                            into,
                            expected_revision,
                        } => {
                            assert_eq!(id, "sql-c");
                            assert_eq!(expected_revision, Some(1));
                            recorded.lock().unwrap().push(Request::SetSqlMeta {
                                id: id.clone(),
                                connection: connection.clone(),
                                into: into.clone(),
                                expected_revision,
                            });
                            // Metadata update succeeds at rev 2 ("SELECT 1;").
                            send_json(
                                reader.get_mut(),
                                &Reply::Cell(Cell {
                                    id: id.clone(),
                                    kind: CellKind::Sql,
                                    source: "SELECT 1;".into(),
                                    revision: 2,
                                    outputs: Vec::new(),
                                    result_revision: None,
                                    result_actor: None,
                                    previous_session: false,
                                    exec_count: None,
                                    exec_ms: None,
                                    collapsed: false,
                                    output_collapsed: false,
                                    sql_connection: connection.clone(),
                                    sql_into: into,
                                    cell_view: None,
                                }),
                            );
                            // Before stream delivers rev 2, another editor merges adjacent SQL cell
                            // D ("SELECT 2;") into C -> rev 3 ("SELECT 1;\n\nSELECT 2;")!
                            let merged_proj = StreamFrame::Projection(Box::new(Projection {
                                cursor: Cursor {
                                    session: sid,
                                    sequence: 2,
                                },
                                state: make_session_state(3),
                                cells: vec![make_sql_state(
                                    "sql-c",
                                    3,
                                    "SELECT 1;\n\nSELECT 2;",
                                    connection.as_deref(),
                                )],
                                runs: Vec::new(),
                            }));
                            let _ = merged_tx.lock().unwrap().send(merged_proj);
                        }
                        other => {
                            recorded.lock().unwrap().push(other);
                            send_json(reader.get_mut(), &Reply::Ok);
                        }
                    }
                });
            }
        });

        let test_client = Client::connect_in(dir.path().to_path_buf(), &session_id).unwrap();
        let attachment = test_client.attach_as(ActorKind::Terminal).unwrap();
        let named = test_client.named(attachment.id().to_owned());
        let (stream, projection) = StreamReader::open(named.clone()).unwrap();
        let mut notebook = Notebook {
            client: named,
            attachment,
            stream,
            cursor: projection.cursor.clone(),
            state: projection.state.clone(),
            cells: projection.cells.clone(),
            cell_previews: HashMap::new(),
            runs: HashMap::new(),
            run_order: Vec::new(),
            fetched_run_outputs: HashMap::new(),
            editor: Editor::new("SELECT 1;", false),
            target: Some(Target {
                id: "sql-c".into(),
                kind: CellKind::Sql,
                revision: 1,
                base: "SELECT 1;".into(),
                sql_connection: None,
                sql_into: None,
            }),
            draft_kind: CellKind::Sql,
            insert_at: None,
            focus: Focus::Input,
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
            default_sql_connection: "warehouse".into(),
            pending_sql_connections: HashMap::from([(
                "sql-c".to_owned(),
                PendingSqlConnection::new("warehouse", 1),
            )]),
        };

        // First `:w` retries pending SQL connection -> SetSqlMeta returns rev 2, and stream
        // delivers merged rev 3 ("SELECT 1;\n\nSELECT 2;") before first save completes!
        let published_id = notebook.publish_with_screen(false, None).unwrap();
        assert_eq!(published_id.as_deref(), Some("sql-c"));
        // Terminal MUST retain exact validated rev 2 & old base (NEVER bump target.revision to 3
        // while keeping "SELECT 1;" in editor!) and MUST record the concurrent merge conflict.
        let target_after = notebook.target.as_ref().expect("target retained");
        assert_eq!(target_after.revision, 2);
        assert_eq!(target_after.base, "SELECT 1;");
        assert_eq!(notebook.editor.source(), "SELECT 1;");
        let conflict = notebook.conflict.as_ref().expect("merge conflict recorded");
        assert_eq!(conflict.revision, 3);
        assert_eq!(conflict.base, "SELECT 1;\n\nSELECT 2;");

        // Second `:w` MUST require explicit conflict resolution and MUST NOT send Request::Edit
        // overwriting the merged cell!
        let err = notebook.publish_with_screen(false, None).unwrap_err();
        assert!(
            err.to_string().contains(":ours") && err.to_string().contains(":theirs"),
            "second save must require explicit conflict resolution: {err:#}"
        );
        assert_eq!(notebook.target.as_ref().unwrap().revision, 2);
        assert_eq!(notebook.editor.source(), "SELECT 1;");
        {
            let calls = received.lock().unwrap();
            assert_eq!(
                calls.len(),
                1,
                "only SetSqlMeta should have been sent (no Edit, no bogus Draft): {calls:?}"
            );
            assert!(matches!(calls[0], Request::SetSqlMeta { .. }));
        }

        // Choosing `:theirs` adopts rev 3 ("SELECT 1;\n\nSELECT 2;") into BOTH target and editor,
        // so a subsequent `:w` is a clean no-op without erasing the merge!
        let theirs = notebook.conflict.take().unwrap();
        notebook.activate(Some(theirs), false, None);
        assert_eq!(notebook.target.as_ref().unwrap().revision, 3);
        assert_eq!(notebook.editor.source(), "SELECT 1;\n\nSELECT 2;");
        notebook.publish_with_screen(false, None).unwrap();
        assert!(
            !received
                .lock()
                .unwrap()
                .iter()
                .any(|r| matches!(r, Request::Edit { .. })),
            "must never send an Edit erasing the merged SQL cell"
        );

        drop(notebook);
        done.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&sock_path);
        let _ = server.join();
    }

    #[test]
    fn edit_and_add_run_replies_update_target_without_false_conflict_or_bogus_draft() {
        use std::io::BufRead;
        use std::os::unix::net::UnixListener;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };

        fn send_json(stream: &mut UnixStream, value: &impl serde::Serialize) {
            let mut bytes = serde_json::to_vec(value).unwrap();
            bytes.push(b'\n');
            let _ = stream.write_all(&bytes);
            let _ = stream.flush();
        }

        let make_session_state = |rev: u64| SessionState {
            path: None,
            lifetime: Lifetime::Editor,
            python: PathBuf::from("/usr/bin/python3"),
            revision: rev,
            saved_revision: 0,
            active: None,
            pending: Vec::new(),
            pause: None,
            drafts: Vec::new(),
            editor_count: 1,
            recovery_available: false,
            recovered_drafts: Vec::new(),
            unknown_runs: Vec::new(),
            stdin_prompt: None,
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            backend: turbobook::colab::KernelBackend::Local,
            drive: None,
            draft_generation: 0,
            kernel_generation: 0,
            drive_sync_in_flight: false,
            drive_sync_operation_id: None,
            last_drive_pull_outcome: None,
        };

        let make_code_state = |id: &str, rev: u64, source: &str| CellState {
            id: id.into(),
            kind: CellKind::Code,
            source: source.into(),
            revision: rev,
            outputs: OutputRange {
                owner: turbobook::protocol::OutputOwner::Cell {
                    id: id.into(),
                    generation: rev,
                },
                count: 0,
            },
            result_revision: None,
            result_actor: None,
            previous_session: false,
            exec_count: None,
            exec_ms: None,
            collapsed: false,
            output_collapsed: false,
            sql_connection: None,
            sql_into: None,
            cell_view: None,
        };

        let dir = tempfile::tempdir().unwrap();
        let session_id = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_owned();
        let sock_path = dir.path().join(format!("{session_id}.sock"));
        let listener = UnixListener::bind(&sock_path).unwrap();
        let received = Arc::new(Mutex::new(Vec::<Request>::new()));
        let server_received = received.clone();
        let done = Arc::new(AtomicBool::new(false));
        let server_done = done.clone();
        let sid_srv = session_id.clone();
        let concurrent_bump = Arc::new(AtomicBool::new(false));
        let server_concurrent = concurrent_bump.clone();
        let (push_tx, push_rx) = std::sync::mpsc::channel::<StreamFrame>();
        let push_rx = Arc::new(Mutex::new(Some(push_rx)));
        let push_tx = Arc::new(Mutex::new(push_tx));
        let seq = Arc::new(std::sync::atomic::AtomicU64::new(1));

        let server = std::thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                if server_done.load(Ordering::SeqCst) {
                    break;
                }
                let sid = sid_srv.clone();
                let recorded = server_received.clone();
                let stream_done = server_done.clone();
                let rx_slot = push_rx.clone();
                let tx = push_tx.clone();
                let seq = seq.clone();
                let concurrent = server_concurrent.clone();
                std::thread::spawn(move || {
                    let mut reader = std::io::BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else {
                        return;
                    };
                    let Ok(req) = serde_json::from_value::<Request>(val["request"].clone()) else {
                        return;
                    };
                    match req {
                        Request::AttachAs { .. } => {
                            send_json(reader.get_mut(), &Reply::Ok);
                            while !stream_done.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::Subscribe { .. } => {
                            let initial_proj = StreamFrame::Projection(Box::new(Projection {
                                cursor: Cursor {
                                    session: sid,
                                    sequence: 1,
                                },
                                state: make_session_state(1),
                                cells: vec![make_code_state("cell-1", 1, "x + 1")],
                                runs: Vec::new(),
                            }));
                            send_json(reader.get_mut(), &initial_proj);
                            let rx = rx_slot.lock().unwrap().take();
                            if let Some(rx) = rx {
                                while !stream_done.load(Ordering::SeqCst) {
                                    if let Ok(frame) = rx.recv_timeout(Duration::from_millis(10)) {
                                        send_json(reader.get_mut(), &frame);
                                    }
                                }
                            }
                        }
                        Request::Edit {
                            cell,
                            revision,
                            source,
                            run,
                        } => {
                            recorded.lock().unwrap().push(Request::Edit {
                                cell: cell.clone(),
                                revision,
                                source: source.clone(),
                                run: run.clone(),
                            });
                            let next_rev = revision + 1;
                            send_json(
                                reader.get_mut(),
                                &Reply::Run(turbobook::protocol::Run {
                                    id: format!("run-edit-{next_rev}"),
                                    cell: Some(cell.clone()),
                                    revision: Some(next_rev),
                                    source: source.clone(),
                                    actor: "terminal".into(),
                                    started: false,
                                    outcome: None,
                                    outputs: Vec::new(),
                                    duration_ms: None,
                                }),
                            );
                            let next_seq = seq.fetch_add(1, Ordering::SeqCst) + 1;
                            let (stream_rev, stream_src) = if concurrent.load(Ordering::SeqCst) {
                                (next_rev + 1, "x + 999".to_owned())
                            } else {
                                (next_rev, source)
                            };
                            let proj = StreamFrame::Projection(Box::new(Projection {
                                cursor: Cursor {
                                    session: sid,
                                    sequence: next_seq,
                                },
                                state: make_session_state(stream_rev),
                                cells: vec![make_code_state(&cell, stream_rev, &stream_src)],
                                runs: Vec::new(),
                            }));
                            let _ = tx.lock().unwrap().send(proj);
                        }
                        Request::Add {
                            kind,
                            source,
                            index,
                            run,
                        } => {
                            recorded.lock().unwrap().push(Request::Add {
                                kind,
                                source: source.clone(),
                                index,
                                run: run.clone(),
                            });
                            send_json(
                                reader.get_mut(),
                                &Reply::Run(turbobook::protocol::Run {
                                    id: "run-add-1".into(),
                                    cell: Some("cell-2".into()),
                                    revision: Some(1),
                                    source: source.clone(),
                                    actor: "terminal".into(),
                                    started: false,
                                    outcome: None,
                                    outputs: Vec::new(),
                                    duration_ms: None,
                                }),
                            );
                            let next_seq = seq.fetch_add(1, Ordering::SeqCst) + 1;
                            let proj = StreamFrame::Projection(Box::new(Projection {
                                cursor: Cursor {
                                    session: sid,
                                    sequence: next_seq,
                                },
                                state: make_session_state(4),
                                cells: vec![
                                    make_code_state("cell-1", 2, "x + 2"),
                                    make_code_state("cell-2", 1, &source),
                                ],
                                runs: Vec::new(),
                            }));
                            let _ = tx.lock().unwrap().send(proj);
                        }
                        other => {
                            recorded.lock().unwrap().push(other);
                            send_json(reader.get_mut(), &Reply::Ok);
                        }
                    }
                });
            }
        });

        let test_client = Client::connect_in(dir.path().to_path_buf(), &session_id).unwrap();
        let attachment = test_client.attach_as(ActorKind::Terminal).unwrap();
        let named = test_client.named(attachment.id().to_owned());
        let (stream, projection) = StreamReader::open(named.clone()).unwrap();
        let mut notebook = Notebook {
            client: named,
            attachment,
            stream,
            cursor: projection.cursor.clone(),
            state: projection.state.clone(),
            cells: projection.cells.clone(),
            cell_previews: HashMap::new(),
            runs: HashMap::new(),
            run_order: Vec::new(),
            fetched_run_outputs: HashMap::new(),
            editor: Editor::new("x + 2", false),
            target: Some(Target {
                id: "cell-1".into(),
                kind: CellKind::Code,
                revision: 1,
                base: "x + 1".into(),
                sql_connection: None,
                sql_into: None,
            }),
            draft_kind: CellKind::Code,
            insert_at: Some(0),
            focus: Focus::Input,
            notice: String::new(),
            last_draft: Some(Draft {
                cell: Some("cell-1".into()),
                base_revision: Some(1),
                base: "x + 1".into(),
                source: "x + 2".into(),
            }),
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

        // 1. Edit + Run (`Ctrl+J`) returns Reply::Run -> target must advance to rev 2 / "x + 2",
        //    conflict stays None, insert_at clears, and prior draft is cleared to None (NOT persisted!).
        let published_id = notebook.publish_with_screen(true, None).unwrap();
        assert_eq!(published_id.as_deref(), Some("cell-1"));
        let target_after = notebook.target.as_ref().expect("target updated");
        assert_eq!(target_after.id, "cell-1");
        assert_eq!(target_after.revision, 2);
        assert_eq!(target_after.base, "x + 2");
        assert!(notebook.insert_at.is_none());
        assert!(notebook.conflict.is_none());
        assert!(notebook.draft().is_none());
        assert!(notebook.last_draft.is_none());
        {
            let calls = received.lock().unwrap();
            assert!(
                matches!(calls.last(), Some(Request::Draft { draft: None })),
                "expected draft cleared to None, got {calls:?}"
            );
            assert!(
                !calls
                    .iter()
                    .any(|r| matches!(r, Request::Draft { draft: Some(_) })),
                "must NEVER send a bogus non-empty Draft after Edit+Run: {calls:?}"
            );
        }

        // 2. Add + Run (`Ctrl+J` on a new cell) returns Reply::Run -> target set to new cell rev 1,
        //    insert_at cleared, conflict stays None, no bogus Draft sent.
        notebook.activate(None, true, Some(1));
        notebook.editor = Editor::new("y = 10", true);
        let added_id = notebook.publish_with_screen(true, None).unwrap();
        assert_eq!(added_id.as_deref(), Some("cell-2"));
        let target_added = notebook.target.as_ref().expect("new target set");
        assert_eq!(target_added.id, "cell-2");
        assert_eq!(target_added.revision, 1);
        assert_eq!(target_added.base, "y = 10");
        assert!(notebook.insert_at.is_none());
        assert!(notebook.conflict.is_none());
        assert!(notebook.draft().is_none());
        assert!(
            !received
                .lock()
                .unwrap()
                .iter()
                .any(|r| matches!(r, Request::Draft { draft: Some(_) })),
            "must NEVER send a bogus Draft after Add+Run"
        );

        // 3. A genuine concurrent edit (rev 4, "x + 999") arriving on stream right after our
        //    Edit+Run (rev 3, "x + 3") STILL records a conflict and preserves rev 3 as target!
        concurrent_bump.store(true, Ordering::SeqCst);
        notebook.target = Some(Target {
            id: "cell-1".into(),
            kind: CellKind::Code,
            revision: 2,
            base: "x + 2".into(),
            sql_connection: None,
            sql_into: None,
        });
        notebook.editor = Editor::new("x + 3", false);
        let _ = notebook.publish_with_screen(true, None).unwrap();
        let target_concurrent = notebook.target.as_ref().expect("target preserved at rev 3");
        assert_eq!(target_concurrent.revision, 3);
        assert_eq!(target_concurrent.base, "x + 3");
        let conflict = notebook
            .conflict
            .as_ref()
            .expect("real concurrent edit must still record conflict");
        assert_eq!(conflict.revision, 4);
        assert_eq!(conflict.base, "x + 999");

        drop(notebook);
        done.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&sock_path);
        let _ = server.join();
    }

    #[test]
    fn set_cell_kind_after_sql_retry_conflict_aborts_and_preserves_concurrent_merge() {
        use std::io::BufRead;
        use std::os::unix::net::UnixListener;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };

        fn send_json(stream: &mut UnixStream, value: &impl serde::Serialize) {
            let mut bytes = serde_json::to_vec(value).unwrap();
            bytes.push(b'\n');
            let _ = stream.write_all(&bytes);
            let _ = stream.flush();
        }

        let make_session_state = |rev: u64| SessionState {
            path: None,
            lifetime: Lifetime::Editor,
            python: PathBuf::from("/usr/bin/python3"),
            revision: rev,
            saved_revision: 0,
            active: None,
            pending: Vec::new(),
            pause: None,
            drafts: Vec::new(),
            editor_count: 1,
            recovery_available: false,
            recovered_drafts: Vec::new(),
            unknown_runs: Vec::new(),
            stdin_prompt: None,
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            backend: turbobook::colab::KernelBackend::Local,
            drive: None,
            draft_generation: 0,
            kernel_generation: 0,
            drive_sync_in_flight: false,
            drive_sync_operation_id: None,
            last_drive_pull_outcome: None,
        };

        let make_cell_state =
            |id: &str, kind: CellKind, rev: u64, source: &str, conn: Option<&str>| CellState {
                id: id.into(),
                kind,
                source: source.into(),
                revision: rev,
                outputs: OutputRange {
                    owner: turbobook::protocol::OutputOwner::Cell {
                        id: id.into(),
                        generation: rev,
                    },
                    count: 0,
                },
                result_revision: None,
                result_actor: None,
                previous_session: false,
                exec_count: None,
                exec_ms: None,
                collapsed: false,
                output_collapsed: false,
                sql_connection: conn.map(str::to_owned),
                sql_into: None,
                cell_view: None,
            };

        let dir = tempfile::tempdir().unwrap();
        let session_id = "abababababababababababababababab".to_owned();
        let sock_path = dir.path().join(format!("{session_id}.sock"));
        let listener = UnixListener::bind(&sock_path).unwrap();
        let received = Arc::new(Mutex::new(Vec::<Request>::new()));
        let server_received = received.clone();
        let done = Arc::new(AtomicBool::new(false));
        let server_done = done.clone();
        let sid_srv = session_id.clone();
        let (push_tx, push_rx) = std::sync::mpsc::channel::<StreamFrame>();
        let push_rx = Arc::new(Mutex::new(Some(push_rx)));
        let push_tx = Arc::new(Mutex::new(push_tx));

        let server = std::thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                if server_done.load(Ordering::SeqCst) {
                    break;
                }
                let sid = sid_srv.clone();
                let recorded = server_received.clone();
                let stream_done = server_done.clone();
                let rx_slot = push_rx.clone();
                let tx = push_tx.clone();
                std::thread::spawn(move || {
                    let mut reader = std::io::BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else {
                        return;
                    };
                    let Ok(req) = serde_json::from_value::<Request>(val["request"].clone()) else {
                        return;
                    };
                    match req {
                        Request::AttachAs { .. } => {
                            send_json(reader.get_mut(), &Reply::Ok);
                            while !stream_done.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::Subscribe { .. } => {
                            let initial_proj = StreamFrame::Projection(Box::new(Projection {
                                cursor: Cursor {
                                    session: sid,
                                    sequence: 1,
                                },
                                state: make_session_state(1),
                                cells: vec![
                                    make_cell_state("sql-c", CellKind::Sql, 1, "SELECT 1;", None),
                                    make_cell_state("sql-d", CellKind::Sql, 1, "SELECT 2;", None),
                                ],
                                runs: Vec::new(),
                            }));
                            send_json(reader.get_mut(), &initial_proj);
                            if let Some(rx) = rx_slot.lock().unwrap().take() {
                                while !stream_done.load(Ordering::SeqCst) {
                                    if let Ok(frame) = rx.recv_timeout(Duration::from_millis(10)) {
                                        send_json(reader.get_mut(), &frame);
                                    }
                                }
                            }
                        }
                        Request::SetSqlMeta {
                            id,
                            connection,
                            into,
                            expected_revision,
                        } => {
                            recorded.lock().unwrap().push(Request::SetSqlMeta {
                                id: id.clone(),
                                connection: connection.clone(),
                                into: into.clone(),
                                expected_revision,
                            });
                            send_json(
                                reader.get_mut(),
                                &Reply::Cell(Cell {
                                    id: id.clone(),
                                    kind: CellKind::Sql,
                                    source: "SELECT 1;".into(),
                                    revision: 2,
                                    outputs: Vec::new(),
                                    result_revision: None,
                                    result_actor: None,
                                    previous_session: false,
                                    exec_count: None,
                                    exec_ms: None,
                                    collapsed: false,
                                    output_collapsed: false,
                                    sql_connection: connection.clone(),
                                    sql_into: into,
                                    cell_view: None,
                                }),
                            );
                            // Concurrent SQL merge arrives on stream as rev 3 BEFORE publish finishes!
                            let merged_proj = StreamFrame::Projection(Box::new(Projection {
                                cursor: Cursor {
                                    session: sid,
                                    sequence: 2,
                                },
                                state: make_session_state(3),
                                cells: vec![make_cell_state(
                                    "sql-c",
                                    CellKind::Sql,
                                    3,
                                    "SELECT 1;\n\nSELECT 2;",
                                    connection.as_deref(),
                                )],
                                runs: Vec::new(),
                            }));
                            let _ = tx.lock().unwrap().send(merged_proj);
                        }
                        Request::SetCellKind {
                            cell,
                            revision,
                            kind,
                        } => {
                            recorded.lock().unwrap().push(Request::SetCellKind {
                                cell: cell.clone(),
                                revision,
                                kind,
                            });
                            let next_rev = revision + 1;
                            let next_source = "SELECT 1;\n\nSELECT 2;".to_owned();
                            send_json(
                                reader.get_mut(),
                                &Reply::Cell(Cell {
                                    id: cell.clone(),
                                    kind,
                                    source: next_source.clone(),
                                    revision: next_rev,
                                    outputs: Vec::new(),
                                    result_revision: None,
                                    result_actor: None,
                                    previous_session: false,
                                    exec_count: None,
                                    exec_ms: None,
                                    collapsed: false,
                                    output_collapsed: false,
                                    sql_connection: None,
                                    sql_into: None,
                                    cell_view: None,
                                }),
                            );
                            let updated_proj = StreamFrame::Projection(Box::new(Projection {
                                cursor: Cursor {
                                    session: sid,
                                    sequence: 3,
                                },
                                state: make_session_state(next_rev),
                                cells: vec![make_cell_state(
                                    &cell,
                                    kind,
                                    next_rev,
                                    &next_source,
                                    None,
                                )],
                                runs: Vec::new(),
                            }));
                            let _ = tx.lock().unwrap().send(updated_proj);
                        }
                        other => {
                            recorded.lock().unwrap().push(other);
                            send_json(reader.get_mut(), &Reply::Ok);
                        }
                    }
                });
            }
        });

        let test_client = Client::connect_in(dir.path().to_path_buf(), &session_id).unwrap();
        let attachment = test_client.attach_as(ActorKind::Terminal).unwrap();
        let named = test_client.named(attachment.id().to_owned());
        let (stream, projection) = StreamReader::open(named.clone()).unwrap();
        let mut notebook = Notebook {
            client: named,
            attachment,
            stream,
            cursor: projection.cursor.clone(),
            state: projection.state.clone(),
            cells: projection.cells.clone(),
            cell_previews: HashMap::new(),
            runs: HashMap::new(),
            run_order: Vec::new(),
            fetched_run_outputs: HashMap::new(),
            editor: Editor::new("SELECT 1;", false),
            target: Some(Target {
                id: "sql-c".into(),
                kind: CellKind::Sql,
                revision: 1,
                base: "SELECT 1;".into(),
                sql_connection: None,
                sql_into: None,
            }),
            draft_kind: CellKind::Sql,
            insert_at: None,
            focus: Focus::Input,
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
            default_sql_connection: "warehouse".into(),
            pending_sql_connections: HashMap::from([(
                "sql-c".to_owned(),
                PendingSqlConnection::new("warehouse", 1),
            )]),
        };

        // Exact repro: Pending SQL connection retry -> user runs `:code` -> initial publish
        // retries SetSqlMeta (rev 2) and records concurrent SQL merge conflict (rev 3) ->
        // `:code` MUST ABORT and MUST NOT send `SetCellKind`!
        let err = notebook
            .set_cell_kind_with_screen(CellKind::Code, None)
            .unwrap_err();
        assert!(
            err.to_string().contains(":ours") && err.to_string().contains(":theirs"),
            "type change must abort on established conflict: {err:#}"
        );
        assert_eq!(notebook.target.as_ref().unwrap().revision, 2);
        assert_eq!(notebook.target.as_ref().unwrap().base, "SELECT 1;");
        assert_eq!(notebook.target.as_ref().unwrap().kind, CellKind::Sql);
        assert_eq!(notebook.editor.source(), "SELECT 1;");
        assert_eq!(
            notebook
                .conflict
                .as_ref()
                .map(|c| (c.revision, c.base.as_str())),
            Some((3, "SELECT 1;\n\nSELECT 2;"))
        );

        // Next `:w` MUST ALSO refuse and MUST NOT send Request::Edit overwriting merged source!
        let save_err = notebook.publish_with_screen(false, None).unwrap_err();
        assert!(
            save_err.to_string().contains(":ours") && save_err.to_string().contains(":theirs"),
            "subsequent :w must still require conflict resolution: {save_err:#}"
        );
        {
            let calls = received.lock().unwrap();
            assert!(
                !calls
                    .iter()
                    .any(|r| matches!(r, Request::SetCellKind { .. })),
                "SetCellKind must NEVER be sent when publish established a conflict: {calls:?}"
            );
            assert!(
                !calls.iter().any(|r| matches!(r, Request::Edit { .. })),
                "Edit must NEVER overwrite the concurrent SQL merge: {calls:?}"
            );
        }

        // Also verify live-cell mismatch check even without pre-existing `self.conflict` (e.g. Focus::Cells):
        notebook.conflict = None;
        notebook.focus = Focus::Cells {
            id: Some("sql-c".into()),
            deleting: false,
        };
        let mismatch_err = notebook
            .set_cell_kind_with_screen(CellKind::Code, None)
            .unwrap_err();
        assert!(
            mismatch_err.to_string().contains(":ours"),
            "must refuse SetCellKind when live cell does not match validated target: {mismatch_err:#}"
        );
        assert!(notebook.conflict.is_some());
        assert!(
            !received
                .lock()
                .unwrap()
                .iter()
                .any(|r| matches!(r, Request::SetCellKind { .. })),
            "SetCellKind must not be sent on live cell mismatch"
        );

        // After resolving via `:theirs`, `:code` succeeds at rev 3 -> rev 4, updating editor and
        // target together so the next `:w` is a clean no-op!
        let theirs = notebook.conflict.take().unwrap();
        notebook.activate(Some(theirs), false, None);
        notebook
            .set_cell_kind_with_screen(CellKind::Code, None)
            .unwrap();
        assert_eq!(notebook.target.as_ref().unwrap().revision, 4);
        assert_eq!(notebook.target.as_ref().unwrap().kind, CellKind::Code);
        assert_eq!(
            notebook.target.as_ref().unwrap().base,
            "SELECT 1;\n\nSELECT 2;"
        );
        assert_eq!(notebook.editor.source(), "SELECT 1;\n\nSELECT 2;");
        notebook.publish_with_screen(false, None).unwrap();
        assert!(
            !received
                .lock()
                .unwrap()
                .iter()
                .any(|r| matches!(r, Request::Edit { .. })),
            "must never send Edit overwriting adopted source after SetCellKind"
        );

        drop(notebook);
        done.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&sock_path);
        let _ = server.join();
    }

    #[test]
    fn delayed_stream_lagged_revision_fetches_current_cell_without_false_conflict() {
        use std::io::BufRead;
        use std::os::unix::net::UnixListener;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicU64, Ordering},
        };

        fn send_json(stream: &mut UnixStream, value: &impl serde::Serialize) {
            let mut bytes = serde_json::to_vec(value).unwrap();
            bytes.push(b'\n');
            let _ = stream.write_all(&bytes);
            let _ = stream.flush();
        }

        let make_session_state = |rev: u64| SessionState {
            path: None,
            lifetime: Lifetime::Editor,
            python: PathBuf::from("/usr/bin/python3"),
            revision: rev,
            saved_revision: 0,
            active: None,
            pending: Vec::new(),
            pause: None,
            drafts: Vec::new(),
            editor_count: 1,
            recovery_available: false,
            recovered_drafts: Vec::new(),
            unknown_runs: Vec::new(),
            stdin_prompt: None,
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            backend: turbobook::colab::KernelBackend::Local,
            drive: None,
            draft_generation: 0,
            kernel_generation: 0,
            drive_sync_in_flight: false,
            drive_sync_operation_id: None,
            last_drive_pull_outcome: None,
        };

        let make_code_state = |id: &str, rev: u64, source: &str| CellState {
            id: id.into(),
            kind: CellKind::Code,
            source: source.into(),
            revision: rev,
            outputs: OutputRange {
                owner: turbobook::protocol::OutputOwner::Cell {
                    id: id.into(),
                    generation: rev,
                },
                count: 0,
            },
            result_revision: None,
            result_actor: None,
            previous_session: false,
            exec_count: None,
            exec_ms: None,
            collapsed: false,
            output_collapsed: false,
            sql_connection: None,
            sql_into: None,
            cell_view: None,
        };

        let dir = tempfile::tempdir().unwrap();
        let session_id = "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd".to_owned();
        let sock_path = dir.path().join(format!("{session_id}.sock"));
        let listener = UnixListener::bind(&sock_path).unwrap();
        let received = Arc::new(Mutex::new(Vec::<Request>::new()));
        let server_received = received.clone();
        let done = Arc::new(AtomicBool::new(false));
        let server_done = done.clone();
        let sid_srv = session_id.clone();
        let server_rev = Arc::new(AtomicU64::new(1));
        let server_source = Arc::new(Mutex::new("x = 1".to_owned()));
        let srv_rev_handle = server_rev.clone();
        let srv_src_handle = server_source.clone();

        let server = std::thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                if server_done.load(Ordering::SeqCst) {
                    break;
                }
                let sid = sid_srv.clone();
                let recorded = server_received.clone();
                let stream_done = server_done.clone();
                let cur_rev = srv_rev_handle.clone();
                let cur_src = srv_src_handle.clone();
                std::thread::spawn(move || {
                    let mut reader = std::io::BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else {
                        return;
                    };
                    let Ok(req) = serde_json::from_value::<Request>(val["request"].clone()) else {
                        return;
                    };
                    match req {
                        Request::AttachAs { .. } => {
                            send_json(reader.get_mut(), &Reply::Ok);
                            while !stream_done.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::Subscribe { .. } => {
                            // Stream intentionally delivers ONLY initial rev 1 and stays lagged
                            // (>250ms delay) across subsequent edits!
                            let initial_proj = StreamFrame::Projection(Box::new(Projection {
                                cursor: Cursor {
                                    session: sid,
                                    sequence: 1,
                                },
                                state: make_session_state(1),
                                cells: vec![make_code_state("cell-lag", 1, "x = 1")],
                                runs: Vec::new(),
                            }));
                            send_json(reader.get_mut(), &initial_proj);
                            while !stream_done.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::GetCell { id } => {
                            recorded
                                .lock()
                                .unwrap()
                                .push(Request::GetCell { id: id.clone() });
                            let rev = cur_rev.load(Ordering::SeqCst);
                            let src = cur_src.lock().unwrap().clone();
                            send_json(
                                reader.get_mut(),
                                &Reply::Cell(Cell {
                                    id,
                                    kind: CellKind::Code,
                                    source: src,
                                    revision: rev,
                                    outputs: Vec::new(),
                                    result_revision: None,
                                    result_actor: None,
                                    previous_session: false,
                                    exec_count: None,
                                    exec_ms: None,
                                    collapsed: false,
                                    output_collapsed: false,
                                    sql_connection: None,
                                    sql_into: None,
                                    cell_view: None,
                                }),
                            );
                        }
                        Request::Edit {
                            cell,
                            revision,
                            source,
                            run,
                        } => {
                            recorded.lock().unwrap().push(Request::Edit {
                                cell: cell.clone(),
                                revision,
                                source: source.clone(),
                                run: run.clone(),
                            });
                            let expected = cur_rev.load(Ordering::SeqCst);
                            assert_eq!(
                                revision, expected,
                                "Edit must use current validated revision (not lagged stream rev 1)"
                            );
                            let next_rev = expected + 1;
                            cur_rev.store(next_rev, Ordering::SeqCst);
                            *cur_src.lock().unwrap() = source.clone();
                            send_json(
                                reader.get_mut(),
                                &Reply::Cell(Cell {
                                    id: cell,
                                    kind: CellKind::Code,
                                    source,
                                    revision: next_rev,
                                    outputs: Vec::new(),
                                    result_revision: None,
                                    result_actor: None,
                                    previous_session: false,
                                    exec_count: None,
                                    exec_ms: None,
                                    collapsed: false,
                                    output_collapsed: false,
                                    sql_connection: None,
                                    sql_into: None,
                                    cell_view: None,
                                }),
                            );
                        }
                        other => {
                            recorded.lock().unwrap().push(other);
                            send_json(reader.get_mut(), &Reply::Ok);
                        }
                    }
                });
            }
        });

        let test_client = Client::connect_in(dir.path().to_path_buf(), &session_id).unwrap();
        let attachment = test_client.attach_as(ActorKind::Terminal).unwrap();
        let named = test_client.named(attachment.id().to_owned());
        let (stream, projection) = StreamReader::open(named.clone()).unwrap();
        let mut notebook = Notebook {
            client: named,
            attachment,
            stream,
            cursor: projection.cursor.clone(),
            state: projection.state.clone(),
            cells: projection.cells.clone(),
            cell_previews: HashMap::new(),
            runs: HashMap::new(),
            run_order: Vec::new(),
            fetched_run_outputs: HashMap::new(),
            editor: Editor::new("x = 2", false),
            target: Some(Target {
                id: "cell-lag".into(),
                kind: CellKind::Code,
                revision: 1,
                base: "x = 1".into(),
                sql_connection: None,
                sql_into: None,
            }),
            draft_kind: CellKind::Code,
            insert_at: None,
            focus: Focus::Input,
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

        // 1. First publish advances server & target to rev 2 ("x = 2"), while stream lags at rev 1!
        notebook.publish_with_screen(false, None).unwrap();
        assert_eq!(
            notebook.cells[0].revision, 1,
            "stream should still be lagged at rev 1"
        );
        assert_eq!(notebook.target.as_ref().unwrap().revision, 2);
        assert_eq!(notebook.target.as_ref().unwrap().base, "x = 2");
        assert!(notebook.conflict.is_none());

        // 2. Second publish edits to "x = 3" while cached stream cell is STILL lagged at rev 1 ->
        //    MUST refresh via GetCell (or retain target rev 2) and succeed cleanly with NO false conflict!
        notebook.editor = Editor::new("x = 3", false);
        notebook.publish_with_screen(false, None).unwrap();
        assert!(
            notebook.conflict.is_none(),
            "lagged rev 1 in stream must NEVER trigger a false conflict"
        );
        assert_eq!(notebook.target.as_ref().unwrap().revision, 3);
        assert_eq!(notebook.target.as_ref().unwrap().base, "x = 3");
        assert_eq!(notebook.editor.source(), "x = 3");

        // 3. When a REAL concurrent edit advances the server to rev 4 (> target rev 3) while the
        //    stream is STILL lagged at rev 1, GetCell fetches rev 4 and merge/conflict triggers!
        server_rev.store(4, Ordering::SeqCst);
        *server_source.lock().unwrap() = "x = 999".to_owned();
        notebook.editor = Editor::new("x = 4", false);
        let conflict_err = notebook.publish_with_screen(false, None).unwrap_err();
        assert!(
            conflict_err.to_string().contains(":ours")
                && conflict_err.to_string().contains(":theirs"),
            "real concurrent server edit > target.revision must still trigger conflict: {conflict_err:#}"
        );
        assert_eq!(
            notebook
                .conflict
                .as_ref()
                .map(|c| (c.revision, c.base.as_str())),
            Some((4, "x = 999"))
        );

        drop(notebook);
        done.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&sock_path);
        let _ = server.join();
    }

    #[test]
    fn terminal_theirs_and_discard_clear_pending_sql_connection_while_ours_retains_it() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicU64, Ordering},
        };
        use turbobook::connections::ConnectionKind;
        use turbobook::protocol::{
            ConnectionSummary, Cursor, ErrorCause, Lifetime, OutputOwner, Projection, Reply,
            Request, Run, SessionState, StreamFrame,
        };

        fn send_json<T: serde::Serialize>(stream: &mut UnixStream, value: &T) {
            let mut bytes = serde_json::to_vec(value).unwrap();
            bytes.push(b'\n');
            let _ = stream.write_all(&bytes);
            let _ = stream.flush();
        }

        let dir = tempfile::tempdir().unwrap();
        let session_id = "a1b2c3d4e5f60718293a4b5c6d7e8f01";
        let sock_path = dir.path().join(format!("{session_id}.sock"));
        let listener = UnixListener::bind(&sock_path).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let done_s = done.clone();
        let received: Arc<Mutex<Vec<Request>>> = Arc::new(Mutex::new(Vec::new()));
        let rec_s = received.clone();
        let server_rev = Arc::new(AtomicU64::new(2));
        let rev_s = server_rev.clone();
        let server_conn = Arc::new(Mutex::new(Some("reporting".to_owned())));
        let conn_s = server_conn.clone();

        let make_state = || SessionState {
            path: None,
            lifetime: Lifetime::Editor,
            python: PathBuf::new(),
            revision: 2,
            saved_revision: 2,
            active: None,
            pending: Vec::new(),
            pause: None,
            drafts: Vec::new(),
            recovered_drafts: Vec::new(),
            recovery_available: false,
            editor_count: 1,
            unknown_runs: Vec::new(),
            stdin_prompt: None,
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            backend: turbobook::colab::KernelBackend::Local,
            drive: None,
            draft_generation: 0,
            kernel_generation: 0,
            drive_sync_in_flight: false,
            drive_sync_operation_id: None,
            last_drive_pull_outcome: None,
        };

        let server = thread::spawn(move || {
            while !done_s.load(Ordering::SeqCst) {
                let Ok((stream, _)) = listener.accept() else {
                    break;
                };
                let done_c = done_s.clone();
                let rec_c = rec_s.clone();
                let rev_c = rev_s.clone();
                let conn_c = conn_s.clone();
                thread::spawn(move || {
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else {
                        return;
                    };
                    let Ok(req) = serde_json::from_value::<Request>(val["request"].clone()) else {
                        return;
                    };
                    match req {
                        Request::AttachAs { .. } => {
                            send_json(reader.get_mut(), &Reply::Ok);
                            while !done_c.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::Subscribe { .. } => {
                            let proj = StreamFrame::Projection(Box::new(Projection {
                                cursor: Cursor {
                                    session: session_id.into(),
                                    sequence: 1,
                                },
                                state: make_state(),
                                cells: vec![CellState {
                                    id: "sql-1".into(),
                                    kind: CellKind::Sql,
                                    source: "SELECT 1".into(),
                                    revision: 1,
                                    outputs: OutputRange {
                                        owner: OutputOwner::Cell {
                                            id: "sql-1".into(),
                                            generation: 0,
                                        },
                                        count: 0,
                                    },
                                    result_revision: None,
                                    result_actor: None,
                                    previous_session: false,
                                    exec_count: None,
                                    exec_ms: None,
                                    collapsed: false,
                                    output_collapsed: false,
                                    sql_connection: None,
                                    sql_into: None,
                                    cell_view: None,
                                }],
                                runs: Vec::new(),
                            }));
                            send_json(reader.get_mut(), &proj);
                            while !done_c.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::Connections => {
                            send_json(
                                reader.get_mut(),
                                &Reply::Connections(vec![
                                    ConnectionSummary {
                                        name: "local".into(),
                                        kind: ConnectionKind::Duckdb,
                                        detail: "in-memory".into(),
                                    },
                                    ConnectionSummary {
                                        name: "reporting".into(),
                                        kind: ConnectionKind::Duckdb,
                                        detail: "reporting.db".into(),
                                    },
                                    ConnectionSummary {
                                        name: "warehouse".into(),
                                        kind: ConnectionKind::Duckdb,
                                        detail: "warehouse.db".into(),
                                    },
                                ]),
                            );
                        }
                        ref req @ Request::SetSqlMeta {
                            ref id,
                            ref connection,
                            ref into,
                            expected_revision,
                        } => {
                            rec_c.lock().unwrap().push(req.clone());
                            let current = rev_c.load(Ordering::SeqCst);
                            if expected_revision != Some(current) {
                                send_json(
                                    reader.get_mut(),
                                    &Reply::Error {
                                        code: "conflict".into(),
                                        cause: Some(ErrorCause::CellChanged),
                                        message: format!(
                                            "cell revision is {current}, expected {expected_revision:?}"
                                        ),
                                    },
                                );
                            } else {
                                let next = rev_c.fetch_add(1, Ordering::SeqCst) + 1;
                                *conn_c.lock().unwrap() = connection.clone();
                                send_json(
                                    reader.get_mut(),
                                    &Reply::Cell(Cell {
                                        id: id.clone(),
                                        kind: CellKind::Sql,
                                        source: "SELECT 1".into(),
                                        revision: next,
                                        outputs: Vec::new(),
                                        result_revision: None,
                                        result_actor: None,
                                        previous_session: false,
                                        exec_count: None,
                                        exec_ms: None,
                                        collapsed: false,
                                        output_collapsed: false,
                                        sql_connection: connection.clone(),
                                        sql_into: into.clone(),
                                        cell_view: None,
                                    }),
                                );
                            }
                        }
                        Request::GetCell { id } => {
                            let current = rev_c.load(Ordering::SeqCst);
                            let conn = conn_c.lock().unwrap().clone();
                            send_json(
                                reader.get_mut(),
                                &Reply::Cell(Cell {
                                    id,
                                    kind: CellKind::Sql,
                                    source: "SELECT 1".into(),
                                    revision: current,
                                    outputs: Vec::new(),
                                    result_revision: None,
                                    result_actor: None,
                                    previous_session: false,
                                    exec_count: None,
                                    exec_ms: None,
                                    collapsed: false,
                                    output_collapsed: false,
                                    sql_connection: conn,
                                    sql_into: None,
                                    cell_view: None,
                                }),
                            );
                        }
                        ref req @ Request::Run {
                            ref cell, revision, ..
                        } => {
                            rec_c.lock().unwrap().push(req.clone());
                            send_json(
                                reader.get_mut(),
                                &Reply::Run(Run {
                                    id: "run-sql-1".into(),
                                    cell: Some(cell.clone()),
                                    revision: Some(revision),
                                    source: "SELECT 1".into(),
                                    actor: "term".into(),
                                    started: true,
                                    outcome: Some(Outcome::Succeeded),
                                    outputs: Vec::new(),
                                    duration_ms: Some(1),
                                }),
                            );
                        }
                        other => {
                            rec_c.lock().unwrap().push(other);
                            send_json(reader.get_mut(), &Reply::Ok);
                        }
                    }
                });
            }
        });

        let test_client = Client::connect_in(dir.path().to_path_buf(), session_id).unwrap();
        let attachment = test_client.attach_as(ActorKind::Terminal).unwrap();
        let named = test_client.named(attachment.id().to_owned());
        let (stream, projection) = StreamReader::open(named.clone()).unwrap();
        let mut notebook = Notebook {
            client: named,
            attachment,
            stream,
            cursor: projection.cursor.clone(),
            state: projection.state.clone(),
            cells: projection.cells.clone(),
            cell_previews: HashMap::new(),
            runs: HashMap::new(),
            run_order: Vec::new(),
            fetched_run_outputs: HashMap::new(),
            editor: Editor::new("SELECT 1", false),
            target: Some(Target {
                id: "sql-1".into(),
                kind: CellKind::Sql,
                revision: 1,
                base: "SELECT 1".into(),
                sql_connection: None,
                sql_into: None,
            }),
            draft_kind: CellKind::Sql,
            insert_at: None,
            focus: Focus::Input,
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

        // 1. Editor B already set connection to `reporting` (rev 2). Editor A runs `:connect warehouse`
        //    against rev 1 -> CellChanged -> records pending `warehouse` AND real conflict at rev 2.
        let err = notebook.connect_sql_apply("warehouse", None).unwrap_err();
        assert!(err.to_string().contains(":theirs"), "{err:#}");
        assert_eq!(
            notebook
                .pending_sql_connections
                .get("sql-1")
                .map(PendingSqlConnection::as_str),
            Some("warehouse")
        );
        assert_eq!(notebook.conflict.as_ref().map(|c| c.revision), Some(2));
        assert_eq!(
            notebook
                .conflict
                .as_ref()
                .and_then(|c| c.sql_connection.as_deref()),
            Some("reporting")
        );

        // 2. Editor A chooses `:theirs` -> clears pending `warehouse`, adopts `reporting`, and next
        //    run sends ONLY `Request::Run` (NO `SetSqlMeta` overwriting `reporting`!).
        received.lock().unwrap().clear();
        notebook.resolve_conflict_with_screen(true, None).unwrap();
        assert!(
            !notebook.pending_sql_connections.contains_key("sql-1"),
            ":theirs must clear pending local SQL connection"
        );
        assert_eq!(
            notebook.displayed_sql_connection(Some("sql-1")),
            "reporting"
        );
        notebook.publish_with_screen(true, None).unwrap();
        {
            let calls = received.lock().unwrap();
            assert!(
                !calls
                    .iter()
                    .any(|r| matches!(r, Request::SetSqlMeta { .. })),
                "next run after :theirs must NOT send pending SetSqlMeta: {calls:?}"
            );
            assert!(
                calls.iter().any(|r| matches!(
                    r,
                    Request::Run {
                        cell,
                        revision: 2,
                        ..
                    } if cell == "sql-1"
                )),
                "next run after :theirs must execute rev 2 with remote connection `reporting`: {calls:?}"
            );
        }
        assert_eq!(server_conn.lock().unwrap().as_deref(), Some("reporting"));

        // 3. `:discard` also clears a pending local SQL connection.
        notebook
            .pending_sql_connections
            .insert("sql-1".into(), PendingSqlConnection::new("warehouse", 1));
        notebook.discard_draft_with_screen(None).unwrap();
        assert!(
            !notebook.pending_sql_connections.contains_key("sql-1"),
            ":discard must clear pending local SQL connection"
        );

        // 4. Choosing `:ours` RETAINS the pending local SQL connection and applies `warehouse`!
        server_rev.store(3, Ordering::SeqCst);
        *server_conn.lock().unwrap() = Some("reporting".into());
        notebook.target = Some(Target {
            id: "sql-1".into(),
            kind: CellKind::Sql,
            revision: 2,
            base: "SELECT 1".into(),
            sql_connection: Some("reporting".into()),
            sql_into: None,
        });
        let err_ours = notebook.connect_sql_apply("warehouse", None).unwrap_err();
        assert!(err_ours.to_string().contains(":ours"), "{err_ours:#}");
        received.lock().unwrap().clear();
        notebook.resolve_conflict_with_screen(false, None).unwrap();
        assert_eq!(server_conn.lock().unwrap().as_deref(), Some("warehouse"));
        assert!(
            received.lock().unwrap().iter().any(|r| matches!(
                r,
                Request::SetSqlMeta {
                    id,
                    connection: Some(c),
                    expected_revision: Some(3),
                    ..
                } if id == "sql-1" && c == "warehouse"
            )),
            ":ours must retain and apply pending local SQL connection"
        );

        drop(notebook);
        done.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&sock_path);
        let _ = server.join();
    }

    #[test]
    fn terminal_connect_and_pending_retry_preserve_authoritative_sql_into_when_stream_lags() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicU64, Ordering},
        };
        use turbobook::connections::ConnectionKind;
        use turbobook::protocol::{
            ConnectionSummary, Cursor, ErrorCause, Lifetime, OutputOwner, Projection, Reply,
            Request, SessionState, StreamFrame,
        };

        fn send_json<T: serde::Serialize>(stream: &mut UnixStream, value: &T) {
            let mut bytes = serde_json::to_vec(value).unwrap();
            bytes.push(b'\n');
            let _ = stream.write_all(&bytes);
            let _ = stream.flush();
        }

        let dir = tempfile::tempdir().unwrap();
        let session_id = "a1b2c3d4e5f60718293a4b5c6d7e8f02";
        let sock_path = dir.path().join(format!("{session_id}.sock"));
        let listener = UnixListener::bind(&sock_path).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let done_s = done.clone();
        let received: Arc<Mutex<Vec<Request>>> = Arc::new(Mutex::new(Vec::new()));
        let rec_s = received.clone();
        let server_rev = Arc::new(AtomicU64::new(2));
        let rev_s = server_rev.clone();
        let server_source = Arc::new(Mutex::new("SELECT 2".to_owned()));
        let src_s = server_source.clone();
        let server_into = Arc::new(Mutex::new(Some("new_result".to_owned())));
        let into_s = server_into.clone();

        let make_state = || SessionState {
            path: None,
            lifetime: Lifetime::Editor,
            python: PathBuf::new(),
            revision: 2,
            saved_revision: 2,
            active: None,
            pending: Vec::new(),
            pause: None,
            drafts: Vec::new(),
            recovered_drafts: Vec::new(),
            recovery_available: false,
            editor_count: 1,
            unknown_runs: Vec::new(),
            stdin_prompt: None,
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            backend: turbobook::colab::KernelBackend::Local,
            drive: None,
            draft_generation: 0,
            kernel_generation: 0,
            drive_sync_in_flight: false,
            drive_sync_operation_id: None,
            last_drive_pull_outcome: None,
        };

        let server = thread::spawn(move || {
            while !done_s.load(Ordering::SeqCst) {
                let Ok((stream, _)) = listener.accept() else {
                    break;
                };
                let done_c = done_s.clone();
                let rec_c = rec_s.clone();
                let rev_c = rev_s.clone();
                let src_c = src_s.clone();
                let into_c = into_s.clone();
                thread::spawn(move || {
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else {
                        return;
                    };
                    let Ok(req) = serde_json::from_value::<Request>(val["request"].clone()) else {
                        return;
                    };
                    match req {
                        Request::AttachAs { .. } => {
                            send_json(reader.get_mut(), &Reply::Ok);
                            while !done_c.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::Subscribe { .. } => {
                            // Stream intentionally lags at rev 1 with `old_result`!
                            let proj = StreamFrame::Projection(Box::new(Projection {
                                cursor: Cursor {
                                    session: session_id.into(),
                                    sequence: 1,
                                },
                                state: make_state(),
                                cells: vec![CellState {
                                    id: "sql-lag".into(),
                                    kind: CellKind::Sql,
                                    source: "SELECT 1".into(),
                                    revision: 1,
                                    outputs: OutputRange {
                                        owner: OutputOwner::Cell {
                                            id: "sql-lag".into(),
                                            generation: 0,
                                        },
                                        count: 0,
                                    },
                                    result_revision: None,
                                    result_actor: None,
                                    previous_session: false,
                                    exec_count: None,
                                    exec_ms: None,
                                    collapsed: false,
                                    output_collapsed: false,
                                    sql_connection: None,
                                    sql_into: Some("old_result".into()),
                                    cell_view: None,
                                }],
                                runs: Vec::new(),
                            }));
                            send_json(reader.get_mut(), &proj);
                            while !done_c.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::Connections => {
                            send_json(
                                reader.get_mut(),
                                &Reply::Connections(vec![
                                    ConnectionSummary {
                                        name: "local".into(),
                                        kind: ConnectionKind::Duckdb,
                                        detail: "in-memory".into(),
                                    },
                                    ConnectionSummary {
                                        name: "warehouse".into(),
                                        kind: ConnectionKind::Duckdb,
                                        detail: "warehouse.db".into(),
                                    },
                                    ConnectionSummary {
                                        name: "analytics".into(),
                                        kind: ConnectionKind::Duckdb,
                                        detail: "analytics.db".into(),
                                    },
                                ]),
                            );
                        }
                        ref req @ Request::Edit {
                            ref cell, revision, ..
                        } => {
                            rec_c.lock().unwrap().push(req.clone());
                            let current = rev_c.load(Ordering::SeqCst);
                            if revision != current {
                                send_json(
                                    reader.get_mut(),
                                    &Reply::Error {
                                        code: "conflict".into(),
                                        cause: Some(ErrorCause::CellChanged),
                                        message: format!(
                                            "cell {cell} rev {current}, expected {revision}"
                                        ),
                                    },
                                );
                            } else {
                                send_json(reader.get_mut(), &Reply::Ok);
                            }
                        }
                        Request::GetCell { id } => {
                            let current = rev_c.load(Ordering::SeqCst);
                            let src = src_c.lock().unwrap().clone();
                            let into = into_c.lock().unwrap().clone();
                            send_json(
                                reader.get_mut(),
                                &Reply::Cell(Cell {
                                    id,
                                    kind: CellKind::Sql,
                                    source: src,
                                    revision: current,
                                    outputs: Vec::new(),
                                    result_revision: None,
                                    result_actor: None,
                                    previous_session: false,
                                    exec_count: None,
                                    exec_ms: None,
                                    collapsed: false,
                                    output_collapsed: false,
                                    sql_connection: None,
                                    sql_into: into,
                                    cell_view: None,
                                }),
                            );
                        }
                        ref req @ Request::SetSqlMeta {
                            ref id,
                            ref connection,
                            ref into,
                            expected_revision,
                        } => {
                            rec_c.lock().unwrap().push(req.clone());
                            let current = rev_c.load(Ordering::SeqCst);
                            assert_eq!(expected_revision, Some(current));
                            let next = rev_c.fetch_add(1, Ordering::SeqCst) + 1;
                            *into_c.lock().unwrap() = into.clone();
                            let src = src_c.lock().unwrap().clone();
                            send_json(
                                reader.get_mut(),
                                &Reply::Cell(Cell {
                                    id: id.clone(),
                                    kind: CellKind::Sql,
                                    source: src,
                                    revision: next,
                                    outputs: Vec::new(),
                                    result_revision: None,
                                    result_actor: None,
                                    previous_session: false,
                                    exec_count: None,
                                    exec_ms: None,
                                    collapsed: false,
                                    output_collapsed: false,
                                    sql_connection: connection.clone(),
                                    sql_into: into.clone(),
                                    cell_view: None,
                                }),
                            );
                        }
                        other => {
                            rec_c.lock().unwrap().push(other);
                            send_json(reader.get_mut(), &Reply::Ok);
                        }
                    }
                });
            }
        });

        let test_client = Client::connect_in(dir.path().to_path_buf(), session_id).unwrap();
        let attachment = test_client.attach_as(ActorKind::Terminal).unwrap();
        let named = test_client.named(attachment.id().to_owned());
        let (stream, projection) = StreamReader::open(named.clone()).unwrap();
        let mut notebook = Notebook {
            client: named,
            attachment,
            stream,
            cursor: projection.cursor.clone(),
            state: projection.state.clone(),
            cells: projection.cells.clone(),
            cell_previews: HashMap::new(),
            runs: HashMap::new(),
            run_order: Vec::new(),
            fetched_run_outputs: HashMap::new(),
            editor: Editor::new("SELECT 999", false),
            target: Some(Target {
                id: "sql-lag".into(),
                kind: CellKind::Sql,
                revision: 1,
                base: "SELECT 1".into(),
                sql_connection: None,
                sql_into: Some("old_result".into()),
            }),
            draft_kind: CellKind::Sql,
            insert_at: None,
            focus: Focus::Input,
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

        // 1. Editor A triggers conflict against rev 2 (`new_result` & "SELECT 2") and accepts `:theirs`
        //    while stream is STILL lagged at rev 1 (`old_result`).
        let conflict_err = notebook.publish_with_screen(false, None).unwrap_err();
        assert!(
            conflict_err.to_string().contains(":theirs"),
            "{conflict_err:#}"
        );
        notebook.resolve_conflict_with_screen(true, None).unwrap();
        assert_eq!(notebook.cells[0].revision, 1);
        assert_eq!(notebook.cells[0].sql_into.as_deref(), Some("old_result"));
        assert_eq!(notebook.target.as_ref().unwrap().revision, 2);
        assert_eq!(
            notebook.target.as_ref().unwrap().sql_into.as_deref(),
            Some("new_result")
        );

        // 2. Direct `:connect warehouse` BEFORE stream catches up MUST preserve `new_result`!
        received.lock().unwrap().clear();
        notebook.connect_sql_apply("warehouse", None).unwrap();
        assert_eq!(server_into.lock().unwrap().as_deref(), Some("new_result"));
        assert!(
            received.lock().unwrap().iter().any(|r| matches!(
                r,
                Request::SetSqlMeta {
                    id,
                    connection: Some(c),
                    into: Some(into),
                    expected_revision: Some(2),
                } if id == "sql-lag" && c == "warehouse" && into == "new_result"
            )),
            "direct :connect must send authoritative sql_into (`new_result`), not stale stream `old_result`"
        );

        // 3. Pending SQL connection retry while stream is STILL lagged at rev 1 MUST ALSO preserve
        //    authoritative `sql_into` (`newer_result`)!
        server_rev.store(4, Ordering::SeqCst);
        *server_into.lock().unwrap() = Some("newer_result".into());
        *server_source.lock().unwrap() = "SELECT 4".into();
        notebook.target = Some(Target {
            id: "sql-lag".into(),
            kind: CellKind::Sql,
            revision: 4,
            base: "SELECT 4".into(),
            sql_connection: Some("warehouse".into()),
            sql_into: Some("newer_result".into()),
        });
        notebook.editor = Editor::new("SELECT 4", false);
        notebook
            .pending_sql_connections
            .insert("sql-lag".into(), PendingSqlConnection::new("analytics", 1));
        received.lock().unwrap().clear();
        notebook.publish_with_screen(false, None).unwrap();
        assert_eq!(server_into.lock().unwrap().as_deref(), Some("newer_result"));
        assert!(
            received.lock().unwrap().iter().any(|r| matches!(
                r,
                Request::SetSqlMeta {
                    id,
                    connection: Some(c),
                    into: Some(into),
                    expected_revision: Some(4),
                } if id == "sql-lag" && c == "analytics" && into == "newer_result"
            )),
            "pending connection retry must send authoritative sql_into (`newer_result`)"
        );

        drop(notebook);
        done.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&sock_path);
        let _ = server.join();
    }

    #[test]
    fn terminal_cell_nav_kind_change_records_conflict_on_metadata_only_revision_bump() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };
        use turbobook::protocol::{
            Cursor, Lifetime, OutputOwner, Projection, Reply, Request, SessionState, StreamFrame,
        };

        fn send_json<T: serde::Serialize>(stream: &mut UnixStream, value: &T) {
            let mut bytes = serde_json::to_vec(value).unwrap();
            bytes.push(b'\n');
            let _ = stream.write_all(&bytes);
            let _ = stream.flush();
        }

        let dir = tempfile::tempdir().unwrap();
        let session_id = "a1b2c3d4e5f60718293a4b5c6d7e8f03";
        let sock_path = dir.path().join(format!("{session_id}.sock"));
        let listener = UnixListener::bind(&sock_path).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let done_s = done.clone();
        let received: Arc<Mutex<Vec<Request>>> = Arc::new(Mutex::new(Vec::new()));
        let rec_s = received.clone();

        let make_state = || SessionState {
            path: None,
            lifetime: Lifetime::Editor,
            python: PathBuf::new(),
            revision: 2,
            saved_revision: 2,
            active: None,
            pending: Vec::new(),
            pause: None,
            drafts: Vec::new(),
            recovered_drafts: Vec::new(),
            recovery_available: false,
            editor_count: 1,
            unknown_runs: Vec::new(),
            stdin_prompt: None,
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            backend: turbobook::colab::KernelBackend::Local,
            drive: None,
            draft_generation: 0,
            kernel_generation: 0,
            drive_sync_in_flight: false,
            drive_sync_operation_id: None,
            last_drive_pull_outcome: None,
        };

        let server = thread::spawn(move || {
            while !done_s.load(Ordering::SeqCst) {
                let Ok((stream, _)) = listener.accept() else {
                    break;
                };
                let done_c = done_s.clone();
                let rec_c = rec_s.clone();
                thread::spawn(move || {
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else {
                        return;
                    };
                    let Ok(req) = serde_json::from_value::<Request>(val["request"].clone()) else {
                        return;
                    };
                    match req {
                        Request::AttachAs { .. } => {
                            send_json(reader.get_mut(), &Reply::Ok);
                            while !done_c.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::Subscribe { .. } => {
                            // Stream already received another editor's metadata-only SQL connection
                            // update (rev 2, same source "SELECT 1;", same kind Sql, conn="reporting").
                            let proj = StreamFrame::Projection(Box::new(Projection {
                                cursor: Cursor {
                                    session: session_id.into(),
                                    sequence: 2,
                                },
                                state: make_state(),
                                cells: vec![CellState {
                                    id: "sql-meta".into(),
                                    kind: CellKind::Sql,
                                    source: "SELECT 1;".into(),
                                    revision: 2,
                                    outputs: OutputRange {
                                        owner: OutputOwner::Cell {
                                            id: "sql-meta".into(),
                                            generation: 0,
                                        },
                                        count: 0,
                                    },
                                    result_revision: None,
                                    result_actor: None,
                                    previous_session: false,
                                    exec_count: None,
                                    exec_ms: None,
                                    collapsed: false,
                                    output_collapsed: false,
                                    sql_connection: Some("reporting".into()),
                                    sql_into: None,
                                    cell_view: None,
                                }],
                                runs: Vec::new(),
                            }));
                            send_json(reader.get_mut(), &proj);
                            while !done_c.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        ref req @ Request::SetCellKind {
                            ref cell,
                            revision,
                            kind,
                        } => {
                            rec_c.lock().unwrap().push(req.clone());
                            send_json(
                                reader.get_mut(),
                                &Reply::Cell(Cell {
                                    id: cell.clone(),
                                    kind,
                                    source: "SELECT 1;".into(),
                                    revision: revision + 1,
                                    outputs: Vec::new(),
                                    result_revision: None,
                                    result_actor: None,
                                    previous_session: false,
                                    exec_count: None,
                                    exec_ms: None,
                                    collapsed: false,
                                    output_collapsed: false,
                                    sql_connection: None,
                                    sql_into: None,
                                    cell_view: None,
                                }),
                            );
                        }
                        other => {
                            rec_c.lock().unwrap().push(other);
                            send_json(reader.get_mut(), &Reply::Ok);
                        }
                    }
                });
            }
        });

        let test_client = Client::connect_in(dir.path().to_path_buf(), session_id).unwrap();
        let attachment = test_client.attach_as(ActorKind::Terminal).unwrap();
        let named = test_client.named(attachment.id().to_owned());
        let (stream, projection) = StreamReader::open(named.clone()).unwrap();
        let mut notebook = Notebook {
            client: named,
            attachment,
            stream,
            cursor: projection.cursor.clone(),
            state: projection.state.clone(),
            cells: projection.cells.clone(),
            cell_previews: HashMap::new(),
            runs: HashMap::new(),
            run_order: Vec::new(),
            fetched_run_outputs: HashMap::new(),
            editor: Editor::new("SELECT 1;", false),
            target: Some(Target {
                id: "sql-meta".into(),
                kind: CellKind::Sql,
                revision: 1,
                base: "SELECT 1;".into(),
                sql_connection: None,
                sql_into: None,
            }),
            draft_kind: CellKind::Sql,
            insert_at: None,
            focus: Focus::Cells {
                id: Some("sql-meta".into()),
                deleting: false,
            },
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

        // Pressing `y`/`:code` in cell-nav after a metadata-only SQL connection revision bump
        // MUST record a real `self.conflict` so `:ours` and `:theirs` work!
        let err = notebook
            .set_cell_kind_with_screen(CellKind::Code, None)
            .unwrap_err();
        assert!(
            err.to_string().contains(":ours") && err.to_string().contains(":theirs"),
            "{err:#}"
        );
        assert!(
            received
                .lock()
                .unwrap()
                .iter()
                .all(|r| !matches!(r, Request::SetCellKind { .. })),
            "SetCellKind must not be sent before resolving metadata-only divergence"
        );
        let conflict = notebook
            .conflict
            .as_ref()
            .expect("metadata-only revision divergence MUST record self.conflict");
        assert_eq!(conflict.revision, 2);
        assert_eq!(conflict.sql_connection.as_deref(), Some("reporting"));

        // 1. `:theirs` executes cleanly (never printing "No edit conflict") and adopts rev 2!
        notebook.resolve_conflict_with_screen(true, None).unwrap();
        assert_eq!(notebook.target.as_ref().unwrap().revision, 2);
        assert!(notebook.conflict.is_none());

        // 2. Also verify `:ours` executes cleanly on a metadata-only conflict!
        notebook.target = Some(Target {
            id: "sql-meta".into(),
            kind: CellKind::Sql,
            revision: 1,
            base: "SELECT 1;".into(),
            sql_connection: None,
            sql_into: None,
        });
        notebook.focus = Focus::Cells {
            id: Some("sql-meta".into()),
            deleting: false,
        };
        let _ = notebook
            .set_cell_kind_with_screen(CellKind::Code, None)
            .unwrap_err();
        assert!(notebook.conflict.is_some());
        notebook.resolve_conflict_with_screen(false, None).unwrap();
        assert_eq!(notebook.target.as_ref().unwrap().revision, 2);
        assert!(notebook.conflict.is_none());

        // 3. After resolving, `:code` now dispatches cleanly at rev 2 -> rev 3!
        notebook
            .set_cell_kind_with_screen(CellKind::Code, None)
            .unwrap();
        assert_eq!(notebook.target.as_ref().unwrap().revision, 3);
        assert_eq!(notebook.target.as_ref().unwrap().kind, CellKind::Code);

        drop(notebook);
        done.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&sock_path);
        let _ = server.join();
    }

    #[test]
    fn delayed_sql_stream_update_and_projection_do_not_cancel_ours_pending_connection() {
        use std::{io::BufRead, os::unix::net::UnixListener};
        use turbobook::protocol::{ConnectionSummary, OutputOwner};

        let dir = tempfile::tempdir().unwrap();
        let session_id = "22334455667788990011aabbccddeeff";
        let sock_path = dir.path().join(format!("{session_id}.sock"));
        let listener = UnixListener::bind(&sock_path).unwrap();

        fn send_json(stream: &mut UnixStream, value: &impl serde::Serialize) {
            let mut bytes = serde_json::to_vec(value).unwrap();
            bytes.push(b'\n');
            let _ = stream.write_all(&bytes);
            let _ = stream.flush();
        }

        let make_state = || SessionState {
            path: None,
            lifetime: Lifetime::Editor,
            python: PathBuf::new(),
            revision: 3,
            saved_revision: 3,
            active: None,
            pending: Vec::new(),
            pause: None,
            drafts: Vec::new(),
            recovered_drafts: Vec::new(),
            recovery_available: false,
            editor_count: 1,
            unknown_runs: Vec::new(),
            stdin_prompt: None,
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            backend: turbobook::colab::KernelBackend::Local,
            drive: None,
            draft_generation: 0,
            kernel_generation: 0,
            drive_sync_in_flight: false,
            drive_sync_operation_id: None,
            last_drive_pull_outcome: None,
        };

        let make_cell_state = |rev: u64, conn: Option<&str>| CellState {
            id: "sql-delayed".into(),
            kind: CellKind::Sql,
            source: "SELECT 1;".into(),
            revision: rev,
            outputs: OutputRange {
                owner: OutputOwner::Cell {
                    id: "sql-delayed".into(),
                    generation: 0,
                },
                count: 0,
            },
            result_revision: None,
            result_actor: None,
            previous_session: false,
            exec_count: None,
            exec_ms: None,
            collapsed: false,
            output_collapsed: false,
            sql_connection: conn.map(str::to_owned),
            sql_into: None,
            cell_view: None,
        };

        let received = Arc::new(Mutex::new(Vec::<Request>::new()));
        let recorded = received.clone();
        let done = Arc::new(AtomicBool::new(false));
        let server_done = done.clone();
        let server = thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if server_done.load(Ordering::SeqCst) {
                    break;
                }
                let rec_c = recorded.clone();
                let done_c = server_done.clone();
                thread::spawn(move || {
                    let mut reader = std::io::BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else {
                        return;
                    };
                    let Ok(req) = serde_json::from_value::<Request>(val["request"].clone()) else {
                        return;
                    };
                    match req {
                        Request::AttachAs { .. } => {
                            send_json(reader.get_mut(), &Reply::Ok);
                            while !done_c.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::Subscribe { .. } => {
                            let proj = StreamFrame::Projection(Box::new(Projection {
                                cursor: Cursor {
                                    session: session_id.into(),
                                    sequence: 1,
                                },
                                state: make_state(),
                                cells: vec![make_cell_state(1, None)],
                                runs: Vec::new(),
                            }));
                            send_json(reader.get_mut(), &proj);
                            while !done_c.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::Connections => {
                            send_json(
                                reader.get_mut(),
                                &Reply::Connections(vec![
                                    ConnectionSummary {
                                        name: "local".into(),
                                        kind: turbobook::connections::ConnectionKind::Duckdb,
                                        detail: ":memory:".into(),
                                    },
                                    ConnectionSummary {
                                        name: "warehouse".into(),
                                        kind: turbobook::connections::ConnectionKind::Postgres,
                                        detail: "postgres://wh".into(),
                                    },
                                    ConnectionSummary {
                                        name: "reporting".into(),
                                        kind: turbobook::connections::ConnectionKind::Postgres,
                                        detail: "postgres://rep".into(),
                                    },
                                ]),
                            );
                        }
                        ref req @ Request::SetSqlMeta {
                            ref id,
                            ref connection,
                            ref into,
                            expected_revision,
                        } => {
                            rec_c.lock().unwrap().push(req.clone());
                            if expected_revision == Some(1) {
                                // Server already moved rev 1 -> rev 2 (warehouse) -> rev 3 (reporting)!
                                send_json(
                                    reader.get_mut(),
                                    &Reply::Error {
                                        code: "changed".into(),
                                        message: "cell revision is 3, expected 1".into(),
                                        cause: Some(ErrorCause::CellChanged),
                                    },
                                );
                            } else {
                                assert_eq!(expected_revision, Some(3));
                                send_json(
                                    reader.get_mut(),
                                    &Reply::Cell(Cell {
                                        id: id.clone(),
                                        kind: CellKind::Sql,
                                        source: "SELECT 1;".into(),
                                        revision: 4,
                                        outputs: Vec::new(),
                                        result_revision: None,
                                        result_actor: None,
                                        previous_session: false,
                                        exec_count: None,
                                        exec_ms: None,
                                        collapsed: false,
                                        output_collapsed: false,
                                        sql_connection: connection.clone(),
                                        sql_into: into.clone(),
                                        cell_view: None,
                                    }),
                                );
                            }
                        }
                        Request::GetCell { id } => {
                            if id == "sql-truly-deleted" {
                                send_json(
                                    reader.get_mut(),
                                    &Reply::Error {
                                        code: "not_found".into(),
                                        message: "cell not found".into(),
                                        cause: Some(ErrorCause::NotFound),
                                    },
                                );
                            } else {
                                send_json(
                                    reader.get_mut(),
                                    &Reply::Cell(Cell {
                                        id,
                                        kind: CellKind::Sql,
                                        source: "SELECT 1;".into(),
                                        revision: 3,
                                        outputs: Vec::new(),
                                        result_revision: None,
                                        result_actor: None,
                                        previous_session: false,
                                        exec_count: None,
                                        exec_ms: None,
                                        collapsed: false,
                                        output_collapsed: false,
                                        sql_connection: Some("reporting".into()),
                                        sql_into: None,
                                        cell_view: None,
                                    }),
                                );
                            }
                        }
                        other => {
                            rec_c.lock().unwrap().push(other);
                            send_json(reader.get_mut(), &Reply::Ok);
                        }
                    }
                });
            }
        });

        let test_client = Client::connect_in(dir.path().to_path_buf(), session_id).unwrap();
        let attachment = test_client.attach_as(ActorKind::Terminal).unwrap();
        let named = test_client.named(attachment.id().to_owned());
        let (stream, projection) = StreamReader::open(named.clone()).unwrap();
        let mut notebook = Notebook {
            client: named,
            attachment,
            stream,
            cursor: projection.cursor.clone(),
            state: projection.state.clone(),
            cells: projection.cells.clone(),
            cell_previews: HashMap::new(),
            runs: HashMap::new(),
            run_order: Vec::new(),
            fetched_run_outputs: HashMap::new(),
            editor: Editor::new("SELECT 1;", true),
            target: Some(Target::from(&projection.cells[0])),
            draft_kind: CellKind::Sql,
            insert_at: None,
            focus: Focus::Input,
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

        // 1. `:connect warehouse` at rev 1 hits CellChanged -> GetCell returns rev 3 (`reporting`).
        let err = notebook.connect_sql_apply("warehouse", None).unwrap_err();
        assert!(err.to_string().contains(":ours"), "{err:#}");
        assert_eq!(notebook.conflict.as_ref().unwrap().revision, 3);
        assert_eq!(
            notebook
                .pending_sql_connections
                .get("sql-delayed")
                .map(|p| (p.as_str(), p.min_revision)),
            Some(("warehouse", 3))
        );

        // 2. Delayed incremental stream update for rev 2 (`warehouse`) MUST NOT cancel pending!
        let mut lines = Vec::new();
        notebook.apply_change(
            SessionChange {
                cursor: Cursor {
                    session: session_id.into(),
                    sequence: 2,
                },
                kind: "sql_meta_updated".into(),
                actor: None,
                state: None,
                cell: Some(CellChange::Upsert {
                    index: 0,
                    cell: make_cell_state(2, Some("warehouse")),
                }),
                run: None,
                edit: None,
            },
            &mut lines,
        );
        assert_eq!(
            notebook
                .pending_sql_connections
                .get("sql-delayed")
                .map(PendingSqlConnection::as_str),
            Some("warehouse"),
            "delayed rev 2 stream update must NOT clear pending SQL connection validated at rev 3"
        );

        // 3. Delayed full Projection containing rev 2 (`warehouse`) MUST NOT cancel pending either!
        notebook.apply_projection(
            Projection {
                cursor: Cursor {
                    session: session_id.into(),
                    sequence: 3,
                },
                state: make_state(),
                cells: vec![make_cell_state(2, Some("warehouse"))],
                runs: Vec::new(),
            },
            false,
            &mut lines,
        );
        assert_eq!(
            notebook
                .pending_sql_connections
                .get("sql-delayed")
                .map(PendingSqlConnection::as_str),
            Some("warehouse"),
            "delayed rev 2 full Projection must NOT clear pending SQL connection validated at rev 3"
        );

        // 3b. Delayed `CellChange::Delete` (cell deleted then undone on server, where GetCell
        //     still returns rev 3) MUST NOT discard pending SQL connection!
        notebook.apply_change(
            SessionChange {
                cursor: Cursor {
                    session: session_id.into(),
                    sequence: 4,
                },
                kind: "cell_deleted".into(),
                actor: None,
                state: None,
                cell: Some(CellChange::Delete {
                    id: "sql-delayed".into(),
                }),
                run: None,
                edit: None,
            },
            &mut lines,
        );
        assert_eq!(
            notebook
                .pending_sql_connections
                .get("sql-delayed")
                .map(PendingSqlConnection::as_str),
            Some("warehouse"),
            "delayed CellChange::Delete for a deleted-then-undone cell must NOT discard pending SQL connection"
        );

        // 3c. Delayed mid-session Projection omitting the deleted-then-undone cell MUST NOT
        //     discard pending SQL connection either!
        notebook.apply_projection(
            Projection {
                cursor: Cursor {
                    session: session_id.into(),
                    sequence: 5,
                },
                state: make_state(),
                cells: Vec::new(),
                runs: Vec::new(),
            },
            false,
            &mut lines,
        );
        assert_eq!(
            notebook
                .pending_sql_connections
                .get("sql-delayed")
                .map(PendingSqlConnection::as_str),
            Some("warehouse"),
            "delayed Projection omitting a deleted-then-undone cell must NOT discard pending SQL connection"
        );

        // 3d. A truly deleted cell (server GetCell confirms not_found) IS pruned cleanly.
        notebook.pending_sql_connections.insert(
            "sql-truly-deleted".into(),
            PendingSqlConnection::new("warehouse", 1),
        );
        notebook.apply_change(
            SessionChange {
                cursor: Cursor {
                    session: session_id.into(),
                    sequence: 6,
                },
                kind: "cell_deleted".into(),
                actor: None,
                state: None,
                cell: Some(CellChange::Delete {
                    id: "sql-truly-deleted".into(),
                }),
                run: None,
                edit: None,
            },
            &mut lines,
        );
        assert!(
            !notebook
                .pending_sql_connections
                .contains_key("sql-truly-deleted"),
            "confirmed server deletion must prune pending SQL connection"
        );

        // 4. Choosing `:ours` applies `warehouse` cleanly on top of rev 3 -> rev 4!
        notebook.resolve_conflict_with_screen(false, None).unwrap();
        assert!(notebook.conflict.is_none());
        assert!(notebook.pending_sql_connections.is_empty());
        assert_eq!(notebook.target.as_ref().unwrap().revision, 4);
        assert_eq!(
            notebook.target.as_ref().unwrap().sql_connection.as_deref(),
            Some("warehouse")
        );
        let calls = received.lock().unwrap().clone();
        assert!(calls.iter().any(|r| matches!(
            r,
            Request::SetSqlMeta {
                id,
                connection: Some(conn),
                expected_revision: Some(3),
                ..
            } if id == "sql-delayed" && conn == "warehouse"
        )));

        drop(notebook);
        done.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&sock_path);
        let _ = server.join();
    }

    #[test]
    fn cell_nav_set_cell_kind_server_cell_changed_records_conflict_for_ours_and_theirs() {
        use std::{io::BufRead, os::unix::net::UnixListener};
        use turbobook::protocol::OutputOwner;

        let dir = tempfile::tempdir().unwrap();
        let session_id = "33445566778899001122aabbccddeeff";
        let sock_path = dir.path().join(format!("{session_id}.sock"));
        let listener = UnixListener::bind(&sock_path).unwrap();

        fn send_json(stream: &mut UnixStream, value: &impl serde::Serialize) {
            let mut bytes = serde_json::to_vec(value).unwrap();
            bytes.push(b'\n');
            let _ = stream.write_all(&bytes);
            let _ = stream.flush();
        }

        let make_state = || SessionState {
            path: None,
            lifetime: Lifetime::Editor,
            python: PathBuf::new(),
            revision: 2,
            saved_revision: 2,
            active: None,
            pending: Vec::new(),
            pause: None,
            drafts: Vec::new(),
            recovered_drafts: Vec::new(),
            recovery_available: false,
            editor_count: 1,
            unknown_runs: Vec::new(),
            stdin_prompt: None,
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            backend: turbobook::colab::KernelBackend::Local,
            drive: None,
            draft_generation: 0,
            kernel_generation: 0,
            drive_sync_in_flight: false,
            drive_sync_operation_id: None,
            last_drive_pull_outcome: None,
        };

        let received = Arc::new(Mutex::new(Vec::<Request>::new()));
        let recorded = received.clone();
        let done = Arc::new(AtomicBool::new(false));
        let server_done = done.clone();
        let server = thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if server_done.load(Ordering::SeqCst) {
                    break;
                }
                let rec_c = recorded.clone();
                let done_c = server_done.clone();
                thread::spawn(move || {
                    let mut reader = std::io::BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else {
                        return;
                    };
                    let Ok(req) = serde_json::from_value::<Request>(val["request"].clone()) else {
                        return;
                    };
                    match req {
                        Request::AttachAs { .. } => {
                            send_json(reader.get_mut(), &Reply::Ok);
                            while !done_c.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Request::Subscribe { .. } => {
                            // Stream is STILL lagged at rev 1 (matching `target.revision == 1`).
                            let proj = StreamFrame::Projection(Box::new(Projection {
                                cursor: Cursor {
                                    session: session_id.into(),
                                    sequence: 1,
                                },
                                state: make_state(),
                                cells: vec![CellState {
                                    id: "md-nav-1".into(),
                                    kind: CellKind::Markdown,
                                    source: "# old heading".into(),
                                    revision: 1,
                                    outputs: OutputRange {
                                        owner: OutputOwner::Cell {
                                            id: "md-nav-1".into(),
                                            generation: 0,
                                        },
                                        count: 0,
                                    },
                                    result_revision: None,
                                    result_actor: None,
                                    previous_session: false,
                                    exec_count: None,
                                    exec_ms: None,
                                    collapsed: false,
                                    output_collapsed: false,
                                    sql_connection: None,
                                    sql_into: None,
                                    cell_view: None,
                                }],
                                runs: Vec::new(),
                            }));
                            send_json(reader.get_mut(), &proj);
                            while !done_c.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                        ref req @ Request::SetCellKind {
                            ref cell,
                            revision,
                            kind,
                        } => {
                            rec_c.lock().unwrap().push(req.clone());
                            if revision == 1 {
                                // Server rejects lagged rev 1 with typed CellChanged!
                                send_json(
                                    reader.get_mut(),
                                    &Reply::Error {
                                        code: "changed".into(),
                                        message: "cell revision is 2, expected 1".into(),
                                        cause: Some(ErrorCause::CellChanged),
                                    },
                                );
                            } else {
                                send_json(
                                    reader.get_mut(),
                                    &Reply::Cell(Cell {
                                        id: cell.clone(),
                                        kind,
                                        source: "# remote heading".into(),
                                        revision: revision + 1,
                                        outputs: Vec::new(),
                                        result_revision: None,
                                        result_actor: None,
                                        previous_session: false,
                                        exec_count: None,
                                        exec_ms: None,
                                        collapsed: false,
                                        output_collapsed: false,
                                        sql_connection: None,
                                        sql_into: None,
                                        cell_view: None,
                                    }),
                                );
                            }
                        }
                        ref req @ Request::GetCell { ref id } => {
                            rec_c.lock().unwrap().push(req.clone());
                            send_json(
                                reader.get_mut(),
                                &Reply::Cell(Cell {
                                    id: id.clone(),
                                    kind: CellKind::Markdown,
                                    source: "# remote heading".into(),
                                    revision: 2,
                                    outputs: Vec::new(),
                                    result_revision: None,
                                    result_actor: None,
                                    previous_session: false,
                                    exec_count: None,
                                    exec_ms: None,
                                    collapsed: false,
                                    output_collapsed: false,
                                    sql_connection: None,
                                    sql_into: None,
                                    cell_view: None,
                                }),
                            );
                        }
                        ref req @ Request::Edit {
                            ref cell,
                            revision,
                            ref source,
                            ..
                        } => {
                            rec_c.lock().unwrap().push(req.clone());
                            send_json(
                                reader.get_mut(),
                                &Reply::Cell(Cell {
                                    id: cell.clone(),
                                    kind: CellKind::Markdown,
                                    source: source.clone(),
                                    revision: revision + 1,
                                    outputs: Vec::new(),
                                    result_revision: None,
                                    result_actor: None,
                                    previous_session: false,
                                    exec_count: None,
                                    exec_ms: None,
                                    collapsed: false,
                                    output_collapsed: false,
                                    sql_connection: None,
                                    sql_into: None,
                                    cell_view: None,
                                }),
                            );
                        }
                        other => {
                            rec_c.lock().unwrap().push(other);
                            send_json(reader.get_mut(), &Reply::Ok);
                        }
                    }
                });
            }
        });

        let test_client = Client::connect_in(dir.path().to_path_buf(), session_id).unwrap();
        let attachment = test_client.attach_as(ActorKind::Terminal).unwrap();
        let named = test_client.named(attachment.id().to_owned());
        let (stream, projection) = StreamReader::open(named.clone()).unwrap();
        let mut notebook = Notebook {
            client: named,
            attachment,
            stream,
            cursor: projection.cursor.clone(),
            state: projection.state.clone(),
            cells: projection.cells.clone(),
            cell_previews: HashMap::new(),
            runs: HashMap::new(),
            run_order: Vec::new(),
            fetched_run_outputs: HashMap::new(),
            editor: Editor::new("# old heading", false),
            target: Some(Target::from(&projection.cells[0])),
            draft_kind: CellKind::Markdown,
            insert_at: None,
            focus: Focus::Cells {
                id: Some("md-nav-1".into()),
                deleting: false,
            },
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

        // 1. Pressing `y`/`:code` in cell-nav when server rejects `SetCellKind` with CellChanged
        //    MUST fetch GetCell, record `self.conflict`, and return `:ours`/`:theirs` guidance!
        let err = notebook
            .set_cell_kind_with_screen(CellKind::Code, None)
            .unwrap_err();
        assert!(
            err.to_string().contains(":ours") && err.to_string().contains(":theirs"),
            "expected conflict resolution guidance, got: {err:#}"
        );
        let conflict = notebook
            .conflict
            .as_ref()
            .expect("SetCellKind CellChanged rejection must record self.conflict");
        assert_eq!(conflict.revision, 2);
        assert_eq!(conflict.base, "# remote heading");
        assert!(
            received
                .lock()
                .unwrap()
                .iter()
                .any(|r| matches!(r, Request::GetCell { id } if id == "md-nav-1"))
        );

        // 1b. Incoming stream update for rev 2 + `analyze_focus` BEFORE `:theirs` MUST NOT
        //     auto-reselect, wipe `self.conflict`, or clobber the editor buffer!
        let mut lines = Vec::new();
        notebook.editor = Editor::new("# unsaved local draft", false);
        notebook.apply_change(
            SessionChange {
                cursor: Cursor {
                    session: session_id.into(),
                    sequence: 2,
                },
                kind: "cell_edited".into(),
                actor: None,
                state: Some(make_state()),
                cell: Some(CellChange::Upsert {
                    index: 0,
                    cell: CellState {
                        id: "md-nav-1".into(),
                        kind: CellKind::Markdown,
                        source: "# remote heading".into(),
                        revision: 2,
                        outputs: OutputRange {
                            owner: OutputOwner::Cell {
                                id: "md-nav-1".into(),
                                generation: 0,
                            },
                            count: 0,
                        },
                        result_revision: None,
                        result_actor: None,
                        previous_session: false,
                        exec_count: None,
                        exec_ms: None,
                        collapsed: false,
                        output_collapsed: false,
                        sql_connection: None,
                        sql_into: None,
                        cell_view: None,
                    },
                }),
                run: None,
                edit: None,
            },
            &mut lines,
        );
        analyze_focus(&mut notebook);
        assert_eq!(
            notebook.conflict.as_ref().map(|c| c.revision),
            Some(2),
            "stream update + analyze_focus must NOT clear unresolved cell-type conflict"
        );
        assert_eq!(
            notebook.editor.source(),
            "# unsaved local draft",
            "stream update + analyze_focus must NOT clobber editor buffer while conflict is unresolved"
        );

        // 2. `:theirs` resolves cleanly (adopts rev 2)!
        notebook.resolve_conflict_with_screen(true, None).unwrap();
        assert!(notebook.conflict.is_none());
        assert_eq!(notebook.target.as_ref().unwrap().revision, 2);
        assert_eq!(notebook.editor.source(), "# remote heading");

        // 3. Re-trigger server CellChanged rejection, process another stream update + analyze_focus,
        //    and verify `:ours` ALSO resolves cleanly with local edits preserved!
        notebook.target = Some(Target::from(&projection.cells[0]));
        notebook.editor = Editor::new("# local ours heading", false);
        notebook.focus = Focus::Cells {
            id: Some("md-nav-1".into()),
            deleting: false,
        };
        let _ = notebook
            .set_cell_kind_with_screen(CellKind::Code, None)
            .unwrap_err();
        assert_eq!(notebook.conflict.as_ref().unwrap().revision, 2);
        notebook.apply_change(
            SessionChange {
                cursor: Cursor {
                    session: session_id.into(),
                    sequence: 3,
                },
                kind: "cell_edited".into(),
                actor: None,
                state: Some(make_state()),
                cell: Some(CellChange::Upsert {
                    index: 0,
                    cell: CellState {
                        id: "md-nav-1".into(),
                        kind: CellKind::Markdown,
                        source: "# remote heading".into(),
                        revision: 2,
                        outputs: OutputRange {
                            owner: OutputOwner::Cell {
                                id: "md-nav-1".into(),
                                generation: 0,
                            },
                            count: 0,
                        },
                        result_revision: None,
                        result_actor: None,
                        previous_session: false,
                        exec_count: None,
                        exec_ms: None,
                        collapsed: false,
                        output_collapsed: false,
                        sql_connection: None,
                        sql_into: None,
                        cell_view: None,
                    },
                }),
                run: None,
                edit: None,
            },
            &mut lines,
        );
        analyze_focus(&mut notebook);
        assert_eq!(notebook.conflict.as_ref().unwrap().revision, 2);
        assert_eq!(notebook.editor.source(), "# local ours heading");
        notebook.resolve_conflict_with_screen(false, None).unwrap();
        assert!(notebook.conflict.is_none());
        assert_eq!(notebook.target.as_ref().unwrap().revision, 3);
        assert_eq!(
            notebook.target.as_ref().unwrap().base,
            "# local ours heading"
        );

        drop(notebook);
        done.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&sock_path);
        let _ = server.join();
    }
}
