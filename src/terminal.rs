use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::{IsTerminal, Stdout, Write, stdout},
    net::Shutdown,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow, bail, ensure};
use crossterm::{
    cursor::{MoveTo, Show},
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
        KeyModifiers, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
        PushKeyboardEnhancementFlags,
    },
    execute, queue,
    terminal::{
        Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
        enable_raw_mode,
    },
};
use ratatui::{
    Terminal, TerminalOptions, Viewport,
    backend::CrosstermBackend,
    layout::{Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use turbobook::{
    client::{self, Attachment, Client, SessionSubscription},
    editor::{Editor, Mode, merge_sources},
    export,
    feedback::Action,
    protocol::{
        Actor, ActorKind, Cell, CellChange, CellKind, CellState, Cursor, Draft, ErrorCause,
        Lifetime, MoveTarget, Outcome, Output, OutputRange, Pause, PauseReason, Projection, Reply,
        Request, Resolution, RunChange, RunScope, RunState, SessionChange, SessionRefusal,
        SessionState, StreamFrame,
    },
};

mod highlight;
mod output;
mod palette;

use palette::PaletteCommand;

type Screen = Terminal<CrosstermBackend<Stdout>>;

const INITIAL_HEIGHT: u16 = 3;
const IDLE_POLL: Duration = Duration::from_millis(40);
const ACTIVE_POLL: Duration = Duration::from_millis(20);
const DRAFT_DEBOUNCE: Duration = Duration::from_millis(100);
const SPINNER_INTERVAL: Duration = Duration::from_millis(90);
const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

fn color_enabled() -> bool {
    static COLOR: OnceLock<bool> = OnceLock::new();
    *COLOR.get_or_init(|| std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty()))
}

fn style_emphasis() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}

fn style_muted() -> Style {
    if color_enabled() {
        Style::new().fg(Color::DarkGray)
    } else {
        Style::new().add_modifier(Modifier::DIM)
    }
}

fn style_action() -> Style {
    if color_enabled() {
        Style::new().fg(Color::Cyan)
    } else {
        Style::new().add_modifier(Modifier::BOLD)
    }
}

fn style_warning() -> Style {
    if color_enabled() {
        Style::new().fg(Color::Yellow)
    } else {
        Style::new().add_modifier(Modifier::BOLD)
    }
}

fn style_error() -> Style {
    if color_enabled() {
        Style::new().fg(Color::Red)
    } else {
        Style::new().add_modifier(Modifier::BOLD)
    }
}

fn style_green() -> Style {
    if color_enabled() {
        Style::new().fg(Color::Green)
    } else {
        Style::default()
    }
}

fn style_markdown_header() -> Style {
    if color_enabled() {
        Style::new().fg(Color::Green).add_modifier(Modifier::BOLD)
    } else {
        Style::new().add_modifier(Modifier::BOLD)
    }
}

fn style_code_header() -> Style {
    if color_enabled() {
        Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
    } else {
        Style::new().add_modifier(Modifier::BOLD)
    }
}

fn style_out_label() -> Style {
    if color_enabled() {
        Style::new().fg(Color::DarkGray)
    } else {
        Style::new().add_modifier(Modifier::DIM)
    }
}

static IN_ALT_SCREEN: AtomicBool = AtomicBool::new(false);

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        let guard = Self;
        execute!(
            stdout(),
            EnableBracketedPaste,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if IN_ALT_SCREEN.swap(false, Ordering::SeqCst) {
            let _ = execute!(stdout(), LeaveAlternateScreen);
        }
        let _ = execute!(
            stdout(),
            PopKeyboardEnhancementFlags,
            DisableBracketedPaste,
            Show
        );
        let _ = disable_raw_mode();
    }
}

struct InlineScreen {
    terminal: Screen,
    height: u16,
    fullscreen: bool,
}

impl InlineScreen {
    fn new(height: u16) -> Result<Self> {
        let (_, term_h) = crossterm::terminal::size().unwrap_or((80, 24));
        let height = height.clamp(1, term_h.max(1));
        let terminal = Terminal::with_options(
            CrosstermBackend::new(stdout()),
            TerminalOptions {
                viewport: Viewport::Inline(height),
            },
        )?;
        Ok(Self {
            terminal,
            height,
            fullscreen: false,
        })
    }

    fn size(&self) -> (u16, u16) {
        crossterm::terminal::size().unwrap_or_else(|_| {
            self.terminal
                .size()
                .map(|s| (s.width, s.height))
                .unwrap_or((80, 24))
        })
    }

    fn on_resize(&mut self) -> Result<()> {
        self.terminal.autoresize()?;
        Ok(())
    }

    fn enter_overview(&mut self) -> Result<()> {
        if self.fullscreen {
            return Ok(());
        }
        self.clear_inline_area();
        execute!(
            stdout(),
            EnterAlternateScreen,
            Clear(ClearType::All),
            MoveTo(0, 0)
        )?;
        IN_ALT_SCREEN.store(true, Ordering::SeqCst);
        self.terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
        self.fullscreen = true;
        Ok(())
    }

    fn leave_overview(&mut self, desired_height: u16) -> Result<()> {
        if !self.fullscreen {
            return Ok(());
        }
        execute!(stdout(), LeaveAlternateScreen, Show)?;
        IN_ALT_SCREEN.store(false, Ordering::SeqCst);
        let (_, term_h) = self.size();
        let target = desired_height.clamp(1, term_h.max(1));
        self.terminal = Terminal::with_options(
            CrosstermBackend::new(stdout()),
            TerminalOptions {
                viewport: Viewport::Inline(target),
            },
        )?;
        self.height = target;
        self.fullscreen = false;
        Ok(())
    }

    fn clear_inline_area(&mut self) {
        let area = self.terminal.get_frame().area();
        let (_, term_h) = self.size();
        let end = area.y.saturating_add(area.height).min(term_h);
        let mut out = stdout();
        for row in area.y..end {
            let _ = queue!(out, MoveTo(0, row), Clear(ClearType::CurrentLine));
        }
        let _ = queue!(out, MoveTo(area.x, area.y));
        let _ = out.flush();
    }

    fn ensure_height(&mut self, desired: u16) -> Result<()> {
        if self.fullscreen {
            self.terminal.autoresize()?;
            return Ok(());
        }
        let (_, term_h) = self.size();
        let target = desired.clamp(1, term_h.max(1));
        if target == self.height {
            return Ok(());
        }
        let y = self
            .terminal
            .get_frame()
            .area()
            .y
            .min(term_h.saturating_sub(1));
        let end = y.saturating_add(self.height).min(term_h);
        // Clear line-by-line rather than ED 0 (`\x1b[J`) from (0,0), which causes
        // tmux and some terminal emulators to push the old chrome into scrollback.
        let mut out = stdout();
        for row in y..end {
            queue!(out, MoveTo(0, row), Clear(ClearType::CurrentLine))?;
        }
        queue!(out, MoveTo(0, y))?;
        out.flush()?;
        self.terminal = Terminal::with_options(
            CrosstermBackend::new(stdout()),
            TerminalOptions {
                viewport: Viewport::Inline(target),
            },
        )?;
        self.height = target;
        Ok(())
    }

    fn insert_before(&mut self, lines: Vec<Line<'static>>) -> Result<()> {
        if lines.is_empty() || self.fullscreen {
            return Ok(());
        }
        self.terminal.autoresize()?;
        let width = self.terminal.size()?.width.max(1) as usize;
        let mut wrapped = Vec::new();
        for line in lines {
            let mut output = Vec::new();
            let mut column = 0;
            for span in line.spans {
                let style = line.style.patch(span.style);
                let mut text = String::new();
                for character in span.content.chars() {
                    let cells = character.width().unwrap_or(0);
                    if column > 0 && column + cells > width {
                        output.push(Span::styled(std::mem::take(&mut text), style));
                        wrapped.push(Line::from(std::mem::take(&mut output)));
                        column = 0;
                    }
                    text.push(character);
                    column += cells;
                }
                output.push(Span::styled(text, style));
            }
            wrapped.push(Line::from(output));
        }
        for batch in wrapped.chunks(256) {
            self.terminal.insert_before(batch.len() as u16, |buffer| {
                Paragraph::new(batch.to_vec()).render(buffer.area, buffer);
            })?;
        }
        Ok(())
    }

    fn cleanup(&mut self) {
        if self.fullscreen {
            let _ = execute!(stdout(), LeaveAlternateScreen, Show);
            IN_ALT_SCREEN.store(false, Ordering::SeqCst);
            self.fullscreen = false;
            return;
        }
        let area = self.terminal.get_frame().area();
        let (_, term_h) = self.size();
        let end = area.y.saturating_add(area.height).min(term_h);
        let mut out = stdout();
        for row in area.y..end {
            let _ = queue!(out, MoveTo(0, row), Clear(ClearType::CurrentLine));
        }
        let _ = queue!(out, MoveTo(area.x, area.y), Show);
        let _ = out.flush();
    }
}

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

struct StreamHandle {
    socket: Option<UnixStream>,
    closed: bool,
}

/// Persistent Subscribe delta stream reader with automatic cursor-based reconnect and resync.
struct StreamReader {
    handle: Arc<Mutex<StreamHandle>>,
    frames: Receiver<Result<StreamFrame>>,
    disconnected: bool,
}

impl StreamReader {
    fn open(client: Client) -> Result<(Self, Projection)> {
        let mut subscription = client.subscribe(None)?;
        let initial = loop {
            match subscription.recv()? {
                Some(StreamFrame::Projection(projection)) => break *projection,
                Some(StreamFrame::Resumed(_)) => continue,
                Some(StreamFrame::Change(_)) => {
                    bail!("Session sent a delta before initial projection.");
                }
                None => bail!("The notebook connection closed before sending initial state."),
            }
        };
        let initial_cursor = initial.cursor.clone();
        let handle = Arc::new(Mutex::new(StreamHandle {
            socket: Some(subscription.shutdown_handle()?),
            closed: false,
        }));
        let (sender, frames) = mpsc::channel();
        let reader_handle = handle.clone();
        thread::Builder::new()
            .name("terminal-stream".into())
            .spawn(move || {
                stream_reader_loop(
                    client,
                    subscription,
                    initial_cursor,
                    &reader_handle,
                    &sender,
                );
            })?;
        Ok((
            Self {
                handle,
                frames,
                disconnected: false,
            },
            initial,
        ))
    }

    fn try_recv(&mut self) -> Result<Option<StreamFrame>> {
        if self.disconnected {
            return Ok(None);
        }
        match self.frames.try_recv() {
            Ok(Ok(frame)) => Ok(Some(frame)),
            Ok(Err(error)) => {
                self.disconnected = true;
                Err(error)
            }
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => {
                self.disconnected = true;
                bail!("The notebook connection closed. Reopen the notebook to reconnect.");
            }
        }
    }

    fn recv_timeout(&mut self, timeout: Duration) -> Result<Option<StreamFrame>> {
        if self.disconnected {
            return Ok(None);
        }
        match self.frames.recv_timeout(timeout) {
            Ok(Ok(frame)) => Ok(Some(frame)),
            Ok(Err(error)) => {
                self.disconnected = true;
                Err(error)
            }
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                self.disconnected = true;
                bail!("The notebook connection closed. Reopen the notebook to reconnect.");
            }
        }
    }
}

impl Drop for StreamReader {
    fn drop(&mut self) {
        let mut handle = self.handle.lock().expect("stream handle lock");
        handle.closed = true;
        if let Some(socket) = handle.socket.take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

fn stream_reader_loop(
    client: Client,
    mut subscription: SessionSubscription,
    initial_cursor: Cursor,
    handle: &Mutex<StreamHandle>,
    sender: &mpsc::Sender<Result<StreamFrame>>,
) {
    let mut cursor = Some(initial_cursor);
    let mut reconnect_attempts = 0usize;
    loop {
        let failure = match subscription.recv() {
            Ok(Some(frame)) => {
                match &frame {
                    StreamFrame::Projection(projection) => {
                        cursor = Some(projection.cursor.clone());
                        reconnect_attempts = 0;
                    }
                    StreamFrame::Change(change) => {
                        cursor = Some(change.cursor.clone());
                        reconnect_attempts = 0;
                    }
                    StreamFrame::Resumed(_) => {
                        reconnect_attempts = 0;
                    }
                }
                if sender.send(Ok(frame)).is_err() {
                    return;
                }
                continue;
            }
            Ok(None) => {
                anyhow!("The notebook connection closed. Reopen the notebook to reconnect.")
            }
            Err(error) => error,
        };
        if handle.lock().expect("stream handle lock").closed {
            return;
        }
        if reconnect_attempts >= 3 {
            let _ = sender.send(Err(failure));
            return;
        }
        reconnect_attempts += 1;
        if reconnect_attempts > 1 {
            thread::sleep(Duration::from_millis(50 * reconnect_attempts as u64));
        }
        if handle.lock().expect("stream handle lock").closed {
            return;
        }
        match client
            .subscribe(cursor.clone())
            .and_then(|next| Ok((next.shutdown_handle()?, next)))
        {
            Ok((socket, next)) => {
                let mut state = handle.lock().expect("stream handle lock");
                if state.closed {
                    return;
                }
                state.socket = Some(socket);
                subscription = next;
            }
            Err(_) if reconnect_attempts < 3 => continue,
            Err(_) => {
                let _ = sender.send(Err(failure));
                return;
            }
        }
    }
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

    fn displayed_sql_connection(&self, target_id: Option<&str>) -> &str {
        if let Some(id) = target_id {
            if let Some(pending) = self.pending_sql_connections.get(id) {
                return pending.as_str();
            }
            if let Some(target) = self.target.as_ref().filter(|t| t.id == id) {
                let stream_rev = self.cells.iter().find(|c| c.id == id).map(|c| c.revision);
                if stream_rev.is_none_or(|rev| rev < target.revision) {
                    return target
                        .sql_connection
                        .as_deref()
                        .filter(|c| !c.is_empty())
                        .unwrap_or("local");
                }
            }
            return self
                .cells
                .iter()
                .find(|c| c.id == id)
                .and_then(|c| c.sql_connection.as_deref())
                .filter(|c| !c.is_empty())
                .unwrap_or("local");
        }
        &self.default_sql_connection
    }

    fn record_pending_sql_connection(
        &mut self,
        cell_id: &str,
        connection: &str,
        min_revision: u64,
    ) {
        let floor = self
            .pending_sql_connections
            .get(cell_id)
            .map_or(min_revision, |existing| {
                existing.min_revision.max(min_revision)
            });
        self.pending_sql_connections.insert(
            cell_id.to_owned(),
            PendingSqlConnection::new(connection, floor),
        );
    }

    fn sync_pending_sql_connection_for_cell(&mut self, cell: &CellState) {
        let Some(pending) = self.pending_sql_connections.get(&cell.id) else {
            return;
        };
        if cell.revision < pending.min_revision {
            return;
        }
        if cell.kind != CellKind::Sql {
            self.pending_sql_connections.remove(&cell.id);
            return;
        }
        let server_conn = cell
            .sql_connection
            .as_deref()
            .filter(|c| !c.is_empty())
            .unwrap_or("local");
        if pending.connection == server_conn {
            self.pending_sql_connections.remove(&cell.id);
        }
    }

    /// Authoritatively verify via `Request::GetCell` before discarding a pending SQL connection
    /// when a stream `CellChange::Delete` or mid-session `Projection` omits the cell, so a
    /// delayed delete/projection for a deleted-then-undone cell NEVER drops the pending
    /// connection needed by `:ours`.
    fn verify_and_prune_missing_pending_sql_connection(&mut self, cell_id: &str) {
        let Some(pending) = self.pending_sql_connections.get(cell_id).cloned() else {
            return;
        };
        match self.request_raw(Request::GetCell {
            id: cell_id.to_owned(),
        }) {
            Ok(Reply::Cell(current)) => {
                if current.kind != CellKind::Sql {
                    self.pending_sql_connections.remove(cell_id);
                    return;
                }
                let server_conn = current
                    .sql_connection
                    .as_deref()
                    .filter(|c| !c.is_empty())
                    .unwrap_or("local");
                if current.revision >= pending.min_revision && pending.connection == server_conn {
                    self.pending_sql_connections.remove(cell_id);
                } else if let Some(entry) = self.pending_sql_connections.get_mut(cell_id) {
                    entry.min_revision = entry.min_revision.max(current.revision);
                }
            }
            Err(error)
                if error
                    .downcast_ref::<SessionRefusal>()
                    .is_some_and(|r| r.code == "not_found") =>
            {
                self.pending_sql_connections.remove(cell_id);
            }
            _ => {
                // Fail safe: preserve the pending SQL connection if authoritative absence
                // could not be confirmed.
            }
        }
    }

    fn configure_sql_cell_connection(
        &mut self,
        cell: Cell,
        connection: &str,
        deferred_run_id: Option<String>,
    ) -> Result<Cell> {
        self.configure_sql_cell_connection_by_id(
            &cell.id,
            cell.revision,
            cell.sql_into.clone(),
            connection,
            deferred_run_id,
        )
    }

    fn configure_sql_cell_connection_by_id(
        &mut self,
        cell_id: &str,
        expected_revision: u64,
        sql_into: Option<String>,
        connection: &str,
        deferred_run_id: Option<String>,
    ) -> Result<Cell> {
        let meta_request = Request::SetSqlMeta {
            id: cell_id.to_owned(),
            connection: Some(connection.to_owned()),
            into: sql_into,
            expected_revision: Some(expected_revision),
        };
        let meta_action = Action::for_request(&meta_request);
        let meta_reply = self.request_raw(meta_request);
        let updated = match meta_reply {
            Ok(Reply::Cell(updated)) => {
                if let Some(target) = self.target.as_ref().filter(|t| t.id == updated.id)
                    && (updated.source != target.base || updated.kind != target.kind)
                {
                    if updated.kind != CellKind::Sql {
                        self.pending_sql_connections.remove(&updated.id);
                    } else {
                        self.record_pending_sql_connection(cell_id, connection, updated.revision);
                    }
                    self.conflict = Some(Target::from(&updated));
                    bail!(
                        "This SQL cell changed in another editor before its SQL connection could be applied; review the latest cell (:ours, :theirs, or :keep) before running."
                    );
                }
                if updated.kind != CellKind::Sql {
                    self.pending_sql_connections.remove(&updated.id);
                    bail!(
                        "Cell type changed from SQL; refusing to run with the pending SQL connection."
                    );
                }
                self.pending_sql_connections.remove(&updated.id);
                if self.target.as_ref().is_some_and(|t| t.id == updated.id) {
                    self.target = Some(Target::from(&updated));
                }
                updated
            }
            Ok(_) => {
                let min_rev = self
                    .cells
                    .iter()
                    .find(|c| c.id == cell_id)
                    .map_or(expected_revision, |c| c.revision.max(expected_revision));
                self.record_pending_sql_connection(cell_id, connection, min_rev);
                bail!("Could not configure the SQL connection.");
            }
            Err(error) => {
                if is_cause(&error, ErrorCause::CellChanged) {
                    if let Ok(Reply::Cell(current)) = self.request_raw(Request::GetCell {
                        id: cell_id.to_owned(),
                    }) {
                        if current.kind != CellKind::Sql {
                            self.pending_sql_connections.remove(cell_id);
                        } else {
                            self.record_pending_sql_connection(
                                cell_id,
                                connection,
                                current.revision,
                            );
                        }
                        // Preserve the original edit base (`self.target`: base_revision, base_source,
                        // base_kind) so the old local buffer can NEVER be submitted against the newer
                        // server revision or silently replaced with another editor's source on retry.
                        // Record `self.conflict` on ANY revision or content divergence (including
                        // metadata-only SQL connection/result-var changes) so `:ours`/`:theirs` work!
                        if self.target.as_ref().is_some_and(|target| {
                            target.id == cell_id
                                && (current.revision != target.revision
                                    || current.source != target.base
                                    || current.kind != target.kind)
                        }) {
                            self.conflict = Some(Target::from(&current));
                        }
                    } else {
                        let min_rev = self
                            .cells
                            .iter()
                            .find(|c| c.id == cell_id)
                            .map_or(expected_revision, |c| c.revision.max(expected_revision));
                        self.record_pending_sql_connection(cell_id, connection, min_rev);
                    }
                    bail!(
                        "This SQL cell changed in another editor before its SQL connection could be applied; review the latest cell (:ours, :theirs, or :keep) before running."
                    );
                }
                let drop_pending = error
                    .downcast_ref::<SessionRefusal>()
                    .is_some_and(|r| r.code == "not_found" || r.message.contains("SQL cell"));
                if drop_pending {
                    self.pending_sql_connections.remove(cell_id);
                } else {
                    let min_rev = self
                        .cells
                        .iter()
                        .find(|c| c.id == cell_id)
                        .map_or(expected_revision, |c| c.revision.max(expected_revision));
                    self.record_pending_sql_connection(cell_id, connection, min_rev);
                }
                return Err(anyhow!(meta_action.message(&error)));
            }
        };
        if let Some(req_id) = deferred_run_id {
            let _ = self.request(Request::Run {
                cell: updated.id.clone(),
                revision: updated.revision,
                request_id: req_id,
            })?;
        }
        Ok(updated)
    }

    fn check_range_sql_connections(
        &self,
        scope: RunScope,
        anchor: Option<&str>,
    ) -> Result<Vec<(String, u64)>> {
        let slice = match scope {
            RunScope::All => &self.cells[..],
            RunScope::Above => {
                let pos = anchor
                    .and_then(|id| self.cells.iter().position(|c| c.id == id))
                    .ok_or_else(|| anyhow!("Cell no longer exists in this notebook."))?;
                &self.cells[..pos]
            }
            RunScope::Below => {
                let pos = anchor
                    .and_then(|id| self.cells.iter().position(|c| c.id == id))
                    .ok_or_else(|| anyhow!("Cell no longer exists in this notebook."))?;
                &self.cells[pos..]
            }
        };
        if !self.pending_sql_connections.is_empty() {
            if matches!(scope, RunScope::All) {
                if let Some((cell_id, pending)) = self.pending_sql_connections.iter().next() {
                    let pending_conn = pending.as_str();
                    bail!(
                        "Cannot run all cells while SQL cell '{cell_id}' has an unapplied connection ('{pending_conn}'); apply or retry that cell's SQL connection first."
                    );
                }
            } else {
                for cell in slice {
                    if let Some(pending) = self.pending_sql_connections.get(&cell.id) {
                        let pending_conn = pending.as_str();
                        bail!(
                            "Cannot run range while SQL cell '{}' has an unapplied connection ('{pending_conn}'); apply or retry that cell's SQL connection first.",
                            cell.id
                        );
                    }
                }
            }
        }
        Ok(slice.iter().map(|c| (c.id.clone(), c.revision)).collect())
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

    fn apply_frame(&mut self, frame: StreamFrame, lines: &mut Vec<Line<'static>>) -> bool {
        match frame {
            StreamFrame::Projection(projection) => {
                self.apply_projection(*projection, false, lines);
                true
            }
            StreamFrame::Change(change) => self.apply_change(*change, lines),
            StreamFrame::Resumed(_) => false,
        }
    }

    fn apply_projection(
        &mut self,
        projection: Projection,
        is_initial: bool,
        lines: &mut Vec<Line<'static>>,
    ) {
        let new_session = is_initial || projection.cursor.session != self.cursor.session;
        self.cursor = projection.cursor;
        self.state = projection.state;
        self.cells = projection.cells;

        let valid_cells: HashSet<&str> = self
            .cells
            .iter()
            .filter(|cell| cell.outputs.count > 0)
            .map(|cell| cell.id.as_str())
            .collect();
        self.cell_previews
            .retain(|id, _| valid_cells.contains(id.as_str()));
        let live_cell_ids: HashSet<String> = self.cells.iter().map(|c| c.id.clone()).collect();
        if new_session {
            self.pending_sql_connections
                .retain(|id, _| live_cell_ids.contains(id));
        } else {
            let missing_pending: Vec<String> = self
                .pending_sql_connections
                .keys()
                .filter(|id| !live_cell_ids.contains(*id))
                .cloned()
                .collect();
            for id in missing_pending {
                self.verify_and_prune_missing_pending_sql_connection(&id);
            }
        }
        let cells_snapshot = self.cells.clone();
        for cell in &cells_snapshot {
            self.sync_pending_sql_connection_for_cell(cell);
        }

        if new_session {
            self.runs.clear();
            self.run_order.clear();
            self.fetched_run_outputs.clear();
            self.started.clear();
            self.finished_runs.clear();
            self.streams.clear();
            for run in projection.runs {
                let id = run.id.clone();
                let count = run.outputs.count;
                let started = run.started;
                let finished = run.outcome.is_some();
                self.run_order.push(id.clone());
                self.runs.insert(id.clone(), run);
                self.fetched_run_outputs.insert(id.clone(), count);
                if started || finished {
                    self.started.insert(id.clone());
                }
                if finished {
                    self.finished_runs.insert(id);
                }
            }
            return;
        }

        // Mid-session Projection (replay invalidation or reconnect resync).
        let mut live_ids = HashSet::with_capacity(projection.runs.len());
        self.run_order.clear();
        self.runs.clear();
        for run in projection.runs {
            let id = run.id.clone();
            live_ids.insert(id.clone());
            self.run_order.push(id.clone());
            self.runs.insert(id, run);
        }
        self.fetched_run_outputs
            .retain(|id, _| live_ids.contains(id));
        self.started.retain(|id| live_ids.contains(id));
        self.finished_runs.retain(|id| live_ids.contains(id));

        let ordered_ids = self.run_order.clone();
        for id in ordered_ids {
            let Some(run) = self.runs.get(&id).cloned() else {
                continue;
            };
            let fetched = self.fetched_run_outputs.get(&id).copied().unwrap_or(0);
            let needs_outputs = run.outputs.count > fetched;
            let newly_started = run.started && !self.started.contains(&id);
            let newly_finished = run.outcome.is_some()
                && self.started.contains(&id)
                && !self.finished_runs.contains(&id);
            if newly_started || needs_outputs {
                self.ensure_run_header(&id, lines);
            }
            if needs_outputs {
                self.fetch_new_run_outputs(&id, &run.outputs, lines);
            }
            if newly_finished
                || (run.outcome.is_some() && needs_outputs && !self.finished_runs.contains(&id))
            {
                self.finish_run_display(&id, lines);
            }
        }
        self.flush_idle_streams(lines);
    }

    fn apply_change(&mut self, change: SessionChange, lines: &mut Vec<Line<'static>>) -> bool {
        if change.cursor.session == self.cursor.session
            && change.cursor.sequence <= self.cursor.sequence
        {
            return false;
        }
        self.cursor = change.cursor;
        if let Some(state) = change.state {
            self.state = state;
        }
        if let Some(cell_change) = change.cell {
            match cell_change {
                CellChange::Upsert { index, cell } => {
                    if cell.outputs.count == 0 {
                        self.cell_previews.remove(&cell.id);
                    }
                    self.sync_pending_sql_connection_for_cell(&cell);
                    if let Some(current) = self
                        .cells
                        .get_mut(index)
                        .filter(|existing| existing.id == cell.id)
                    {
                        *current = cell;
                    } else if let Some(pos) = self.cells.iter().position(|c| c.id == cell.id) {
                        self.cells.remove(pos);
                        let target_index = index.min(self.cells.len());
                        self.cells.insert(target_index, cell);
                    } else {
                        let target_index = index.min(self.cells.len());
                        self.cells.insert(target_index, cell);
                    }
                }
                CellChange::Delete { id } => {
                    self.cells.retain(|cell| cell.id != id);
                    self.cell_previews.remove(&id);
                    if self.pending_sql_connections.contains_key(&id) {
                        self.verify_and_prune_missing_pending_sql_connection(&id);
                    }
                }
                CellChange::Move { id, index } => {
                    if let Some(pos) = self.cells.iter().position(|cell| cell.id == id) {
                        let cell = self.cells.remove(pos);
                        let target_index = index.min(self.cells.len());
                        self.cells.insert(target_index, cell);
                    }
                }
            }
        }
        if let Some(run_change) = change.run {
            match run_change {
                RunChange::Upsert { run } => {
                    let id = run.id.clone();
                    let outputs = run.outputs.clone();
                    let outcome = run.outcome;
                    if !self.runs.contains_key(&id) {
                        self.run_order.push(id.clone());
                    }
                    self.runs.insert(id.clone(), run);
                    if change.kind == "run_started" {
                        self.ensure_run_header(&id, lines);
                    }
                    let fetched = self.fetched_run_outputs.get(&id).copied().unwrap_or(0);
                    if outputs.count > fetched {
                        self.ensure_run_header(&id, lines);
                        self.fetch_new_run_outputs(&id, &outputs, lines);
                    }
                    if change.kind == "run_finished"
                        || (outcome.is_some()
                            && self.started.contains(&id)
                            && !self.finished_runs.contains(&id))
                    {
                        self.finish_run_display(&id, lines);
                    } else if change.kind == "worker_lost" && self.state.active.is_none() {
                        lines.push(Line::styled(
                            "Python process ended. Queue paused.",
                            style_warning(),
                        ));
                    }
                }
                RunChange::Output { id, outputs } => {
                    if let Some(run) = self.runs.get_mut(&id) {
                        run.outputs = outputs.clone();
                    }
                    self.ensure_run_header(&id, lines);
                    self.fetch_new_run_outputs(&id, &outputs, lines);
                }
            }
        }
        self.flush_idle_streams(lines);
        true
    }

    fn flush_idle_streams(&mut self, lines: &mut Vec<Line<'static>>) {
        if self.state.active.is_none() {
            let colored = color_enabled();
            let streams = std::mem::take(&mut self.streams);
            for (_, (name, mut buffer, mut style)) in streams {
                if let Some(tail) = buffer.finish() {
                    lines.push(output::styled_line_colored(
                        &tail,
                        stream_style(name.as_deref()),
                        &mut style,
                        colored,
                    ));
                }
            }
        }
    }

    fn active_progress_line(&self) -> Option<String> {
        let active = self.state.active.as_deref()?;
        let (_, buffer, _) = self.streams.get(active)?;
        let partial = buffer.partial();
        if partial.trim().is_empty() {
            return None;
        }
        let mut style = Style::default();
        let line = output::styled_line_colored(partial, Style::default(), &mut style, false);
        let text = line.to_string();
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }

    fn drain_stream(&mut self, screen: &mut InlineScreen) -> Result<bool> {
        self.drain_stream_opt(Some(screen))
    }

    fn drain_stream_opt(&mut self, screen: Option<&mut InlineScreen>) -> Result<bool> {
        let mut lines = Vec::new();
        let mut changed = false;
        while let Some(frame) = self.stream.try_recv()? {
            changed |= self.apply_frame(frame, &mut lines);
        }
        if changed {
            analyze_focus(self);
            if let Some(screen) = screen {
                self.emit_lines(screen, lines)?;
                self.review_pause(screen)?;
            }
        }
        Ok(changed)
    }

    fn sync_stream_until<F>(
        &mut self,
        screen: &mut InlineScreen,
        timeout: Duration,
        ready: F,
    ) -> Result<()>
    where
        F: FnMut(&Self) -> bool,
    {
        self.sync_stream_until_opt(Some(screen), timeout, ready)
    }

    fn sync_stream_until_opt<F>(
        &mut self,
        screen: Option<&mut InlineScreen>,
        timeout: Duration,
        mut ready: F,
    ) -> Result<()>
    where
        F: FnMut(&Self) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut lines = Vec::new();
        let mut changed = false;
        while !ready(self) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match self.stream.recv_timeout(remaining)? {
                Some(frame) => {
                    changed |= self.apply_frame(frame, &mut lines);
                }
                None => break,
            }
        }
        if changed {
            analyze_focus(self);
            if let Some(screen) = screen {
                self.emit_lines(screen, lines)?;
                self.review_pause(screen)?;
            }
        }
        Ok(())
    }

    fn emit_lines(&mut self, screen: &mut InlineScreen, lines: Vec<Line<'static>>) -> Result<()> {
        if lines.is_empty() {
            return Ok(());
        }
        if self.view_mode == ViewMode::Overview {
            self.pending_scrollback.extend(lines);
            return Ok(());
        }
        screen.insert_before(lines)?;
        self.has_scrollback = true;
        Ok(())
    }

    fn emit_command_lines(
        &mut self,
        screen: &mut InlineScreen,
        lines: Vec<Line<'static>>,
    ) -> Result<()> {
        if lines.is_empty() {
            return Ok(());
        }
        if self.view_mode == ViewMode::Overview {
            self.overview_output = lines;
            return Ok(());
        }
        screen.insert_before(lines)?;
        self.has_scrollback = true;
        Ok(())
    }

    fn push_cell_separator(&mut self, lines: &mut Vec<Line<'static>>) {
        if self.has_scrollback || !lines.is_empty() {
            lines.push(Line::raw(""));
        }
    }

    fn show_existing(&mut self, screen: &mut InlineScreen) -> Result<()> {
        let colored = color_enabled();
        let cells = self.cells.clone();
        let mut lines = Vec::new();
        for (index, cell) in cells.iter().enumerate() {
            self.push_cell_separator(&mut lines);
            match cell.kind {
                CellKind::Markdown => {
                    lines.push(Line::styled(
                        format!("Md [{}]", index + 1),
                        style_markdown_header(),
                    ));
                    lines.extend(highlight::render_markdown_lines(&cell.source, colored));
                }
                CellKind::Code | CellKind::Sql => {
                    let prefix = if cell.kind == CellKind::Sql {
                        format!("SQL [{}]:", index + 1)
                    } else {
                        format!("In [{}]:", index + 1)
                    };
                    let mut header = vec![Span::styled(prefix, style_code_header())];
                    if cell.previous_session {
                        header.push(Span::styled(" · saved result", style_muted()));
                    }
                    if let Some(ms) = cell.exec_ms {
                        header.push(Span::styled(
                            format!(" · {}", output::format_duration(ms)),
                            style_muted(),
                        ));
                    }
                    lines.push(Line::from(header));
                    lines.extend(highlight::highlight_python_lines(&cell.source, colored));
                    let out_label = format!("Out [{}]:", index + 1);
                    let mut last_preview = None;
                    for output_idx in 0..cell.outputs.count {
                        if let Ok(item) = self.client.fetch_output(&cell.outputs, output_idx) {
                            if let Some(summary) = output::summarize_output(&item) {
                                last_preview = Some(summary);
                            }
                            lines.extend(output_lines(&item, Some(&out_label), colored));
                        }
                    }
                    if let Some(summary) = last_preview {
                        self.cell_previews.insert(cell.id.clone(), summary);
                    }
                }
            }
        }
        self.emit_lines(screen, lines)
    }

    fn review_pause(&mut self, screen: &mut InlineScreen) -> Result<()> {
        let pause = self
            .state
            .pause
            .clone()
            .filter(|pause| pause.reason == PauseReason::SourceChanged);
        if pause == self.reviewed_pause {
            return Ok(());
        }
        if let Some(ref pause) = pause {
            let (run_source, run_cell) = if let Some(run) = self.runs.get(&pause.run) {
                (run.source.clone(), run.cell.clone())
            } else {
                let Reply::Run(run) = self.request(Request::GetRun {
                    id: pause.run.clone(),
                })?
                else {
                    bail!("Could not read the queued code.");
                };
                (run.source, run.cell)
            };
            let current_source = self
                .cells
                .iter()
                .find(|cell| Some(&cell.id) == run_cell.as_ref())
                .map_or_else(|| "(cell deleted)".to_owned(), |cell| cell.source.clone());
            let mut lines = Vec::new();
            self.push_cell_separator(&mut lines);
            lines.extend(source_choice(
                "Original code",
                &run_source,
                "Updated code",
                &current_source,
            ));
            lines.push(Line::styled(
                "Choose :resolve current or :resolve cancel.",
                style_action(),
            ));
            self.emit_lines(screen, lines)?;
        }
        self.reviewed_pause = pause;
        Ok(())
    }

    fn resolve_run(&self, value: &str) -> Result<String> {
        let Some(number) = value.strip_prefix('#') else {
            return Ok(value.to_owned());
        };
        let entry = number.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
        entry
            .and_then(|n| self.run_order.get(n))
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Choose a run number from :history."))
    }

    fn ensure_run_header(&mut self, id: &str, lines: &mut Vec<Line<'static>>) {
        if !self.started.insert(id.into()) {
            return;
        }
        let Some(run) = self.runs.get(id).cloned() else {
            return;
        };
        let colored = color_enabled();
        self.push_cell_separator(lines);
        let (title, header_style) = if let Some(index) = run
            .cell
            .as_ref()
            .and_then(|cell_id| self.cells.iter().position(|c| c.id == *cell_id))
        {
            let cell = &self.cells[index];
            if cell.kind == CellKind::Sql {
                let conn = visible_text(
                    cell.sql_connection
                        .as_deref()
                        .filter(|c| !c.is_empty())
                        .unwrap_or("local"),
                );
                let suffix = cell
                    .sql_into
                    .as_deref()
                    .filter(|v| !v.is_empty())
                    .map(|v| format!(" → {}", visible_text(v)))
                    .unwrap_or_default();
                (
                    format!("SQL [{}] @{conn}{suffix}:", index + 1),
                    style_code_header(),
                )
            } else {
                (format!("In [{}]:", index + 1), style_code_header())
            }
        } else if run.cell.is_some() {
            ("In [deleted cell]:".into(), style_warning())
        } else {
            ("Scratch run:".into(), style_code_header())
        };
        lines.push(Line::styled(title, header_style));
        lines.extend(highlight::highlight_python_lines(&run.source, colored));
    }

    fn run_out_label(&self, id: &str) -> String {
        self.runs
            .get(id)
            .and_then(|run| run.cell.as_ref())
            .and_then(|cell_id| self.cells.iter().position(|c| c.id == *cell_id))
            .map_or_else(|| "Out:".into(), |index| format!("Out [{}]:", index + 1))
    }

    fn fetch_new_run_outputs(
        &mut self,
        id: &str,
        outputs: &OutputRange,
        lines: &mut Vec<Line<'static>>,
    ) {
        let fetched = self.fetched_run_outputs.get(id).copied().unwrap_or(0);
        if outputs.count <= fetched {
            return;
        }
        let cell_id = self.runs.get(id).and_then(|run| run.cell.clone());
        let out_label = self.run_out_label(id);
        for index in fetched..outputs.count {
            match self.client.fetch_output(outputs, index) {
                Ok(item) => {
                    if let (Some(cid), Some(summary)) = (&cell_id, output::summarize_output(&item))
                    {
                        self.cell_previews.insert(cid.clone(), summary);
                    }
                    self.stream_output(id, &item, &out_label, lines);
                }
                Err(_) => {
                    // Output may have been pruned or cell cleared; stop fetching stale indices.
                    break;
                }
            }
        }
        self.fetched_run_outputs.insert(id.into(), outputs.count);
    }

    fn finish_run_display(&mut self, id: &str, lines: &mut Vec<Line<'static>>) {
        if !self.finished_runs.insert(id.into()) {
            return;
        }
        self.flush_stream(id, lines);
        let Some(run) = self.runs.get(id) else {
            return;
        };
        let duration = run.duration_ms.map(output::format_duration);
        match (run.outcome, duration) {
            (Some(Outcome::Succeeded), Some(dur)) => {
                lines.push(Line::styled(format!("✓ {dur}"), style_muted()));
            }
            (Some(Outcome::Failed), Some(dur)) => {
                lines.push(Line::styled(format!("✗ failed · {dur}"), style_error()));
            }
            (Some(Outcome::Failed), None) => {
                lines.push(Line::styled("✗ failed", style_error()));
            }
            (Some(Outcome::Interrupted), Some(dur)) => {
                lines.push(Line::styled(
                    format!("⊘ interrupted · {dur}"),
                    style_warning(),
                ));
            }
            (Some(Outcome::Interrupted), None) => {
                lines.push(Line::styled("⊘ interrupted", style_warning()));
            }
            (Some(Outcome::Canceled), _) => {
                lines.push(Line::styled("⊘ canceled", style_muted()));
            }
            (Some(Outcome::Unknown), _) => {
                lines.push(Line::styled("? unknown outcome", style_warning()));
            }
            _ => {}
        }
    }

    fn stream_output(
        &mut self,
        id: &str,
        output: &Output,
        out_label: &str,
        lines: &mut Vec<Line<'static>>,
    ) {
        let colored = color_enabled();
        let is_stream = matches!(output.kind.as_str(), "stream" | "stdout" | "stderr");
        if !is_stream {
            self.flush_stream(id, lines);
            lines.extend(output_lines(output, Some(out_label), colored));
            return;
        }
        let name = output.name.clone().or_else(|| Some(output.kind.clone()));
        if self.streams.get(id).is_some_and(|(old, _, _)| *old != name) {
            self.flush_stream(id, lines);
        }
        let (_, buffer, style) = self.streams.entry(id.into()).or_insert_with(|| {
            (
                name.clone(),
                output::StreamBuffer::default(),
                stream_style(name.as_deref()),
            )
        });
        let base = stream_style(name.as_deref());
        if let Some(text) = &output.text {
            for completed in buffer.push(text) {
                lines.push(output::styled_line_colored(
                    &completed, base, style, colored,
                ));
            }
        }
    }

    fn flush_stream(&mut self, id: &str, lines: &mut Vec<Line<'static>>) {
        if let Some((name, mut buffer, mut style)) = self.streams.remove(id)
            && let Some(tail) = buffer.finish()
        {
            lines.push(output::styled_line_colored(
                &tail,
                stream_style(name.as_deref()),
                &mut style,
                color_enabled(),
            ));
        }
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

    fn discard_draft_with_screen(&mut self, screen: Option<&mut InlineScreen>) -> Result<()> {
        self.drain_stream_opt(screen)?;
        if let Some(target) = &self.target {
            self.pending_sql_connections.remove(&target.id);
        }
        if let Some(conflict) = &self.conflict {
            self.pending_sql_connections.remove(&conflict.id);
        }
        let target = self.target.as_ref().map(|target| {
            self.cells
                .iter()
                .find(|cell| cell.id == target.id)
                .filter(|cell| cell.revision >= target.revision)
                .map(Target::from)
                .unwrap_or_else(|| target.clone())
        });
        self.activate(target, false, None);
        self.send_draft()?;
        self.notice = "Draft discarded".into();
        Ok(())
    }

    fn resolve_conflict_with_screen(
        &mut self,
        accept_theirs: bool,
        screen: Option<&mut InlineScreen>,
    ) -> Result<()> {
        let published = self
            .conflict
            .take()
            .ok_or_else(|| anyhow::anyhow!("No edit conflict"))?;
        if accept_theirs {
            // Accepting `:theirs` discards any pending local SQL connection for this cell so a
            // later save/run uses the remote connection instead of overwriting it!
            self.pending_sql_connections.remove(&published.id);
            self.activate(Some(published), false, None);
        } else {
            // Explicitly choosing `:ours` retains any pending local SQL connection (advancing its
            // minimum validated revision so older delayed stream frames cannot cancel it) and publishes!
            if let Some(pending) = self.pending_sql_connections.get_mut(&published.id) {
                pending.min_revision = pending.min_revision.max(published.revision);
            }
            self.target = Some(published);
            self.publish_with_screen(false, screen)?;
        }
        Ok(())
    }

    fn navigate(&mut self, id: Option<String>) {
        let id = id.or_else(|| self.cells.last().map(|cell| cell.id.clone()));
        let target = id
            .as_ref()
            .and_then(|id| self.cells.iter().find(|cell| cell.id == *id))
            .map(Target::from);
        self.activate(target, false, None);
        self.focus = Focus::Cells {
            id,
            deleting: false,
        };
    }

    fn resolve_target_merge(
        &mut self,
        target: &Target,
        source: &mut String,
        published: Target,
        run: bool,
    ) -> Result<()> {
        if published.revision <= target.revision {
            // Never run concurrent-edit merge logic against a lagged stream revision or the
            // already-validated target revision.
            return Ok(());
        }
        let has_pending_sql = self.pending_sql_connections.contains_key(&target.id);
        let has_conflict = self.conflict.as_ref().is_some_and(|c| c.id == target.id);
        // Check kind divergence BEFORE any automatic merge or adoption!
        if published.kind != target.kind {
            if published.kind != CellKind::Sql {
                self.pending_sql_connections.remove(&target.id);
            }
            self.conflict = Some(published);
            bail!(
                "Cell type changed in another editor. Choose :ours for your edits, :theirs for the latest code, or :keep for a new cell."
            );
        }
        // If source diverged on the server, never silently auto-adopt or auto-execute
        // another editor's source (nor auto-merge across a pending SQL connection retry
        // or an unresolved concurrent conflict).
        if published.base != target.base {
            if *source == target.base {
                if run || has_pending_sql || has_conflict {
                    self.conflict = Some(published);
                    bail!(
                        "Cell changed in another editor. Choose :ours for your edits, :theirs for the latest code, or :keep for a new cell."
                    );
                }
                *source = published.base.clone();
            } else if has_pending_sql {
                self.conflict = Some(published);
                bail!(
                    "This SQL cell changed in another editor before its SQL connection could be applied. Choose :ours for your edits, :theirs for the latest code, or :keep for a new cell."
                );
            } else if has_conflict {
                self.conflict = Some(published);
                bail!(
                    "Cell changed in another editor. Choose :ours for your edits, :theirs for the latest code, or :keep for a new cell."
                );
            } else {
                *source = match merge_sources(&target.base, source, &published.base) {
                    Ok(merged) => merged,
                    Err(_) => {
                        self.conflict = Some(published);
                        bail!(
                            "Choose :ours for your edits, :theirs for the latest code, or :keep for a new cell."
                        );
                    }
                };
            }
        } else if has_pending_sql {
            // Another editor updated SQL metadata on this cell while a pending SQL connection
            // retry was outstanding; require explicit resolution before overwriting it.
            self.conflict = Some(published);
            bail!(
                "This SQL cell's metadata changed in another editor before its SQL connection could be applied. Choose :ours for your edits, :theirs for the latest code, or :keep for a new cell."
            );
        }
        self.draft_kind = published.kind;
        self.target = Some(published);
        self.editor.sync(
            source,
            self.editor.cursor(),
            self.editor.mode() == Mode::Insert,
        );
        Ok(())
    }

    fn submit_publish_requests(
        &mut self,
        run: bool,
        source: &mut String,
        mut screen: Option<&mut InlineScreen>,
    ) -> Result<Option<PublishOutcome>> {
        let mut attempt = 0;
        let result = loop {
            let kind = self.active_kind();
            let should_execute = run && kind.is_executable();
            let is_markdown_submit = run && kind == CellKind::Markdown;
            let before_seq = self.cursor.sequence;
            let request_id = should_execute.then(|| uuid::Uuid::new_v4().simple().to_string());
            let mut deferred_sql_run_id = None;
            let mut pending_sql_conn: Option<String> = None;
            let request = if let Some(target) = self.target.clone() {
                let pending_for_target = (kind == CellKind::Sql)
                    .then(|| {
                        self.pending_sql_connections
                            .get(&target.id)
                            .map(|pending| pending.connection.clone())
                    })
                    .flatten();
                if *source == target.base {
                    if let Some(desired_conn) = pending_for_target {
                        if let Some(live_cell) = self.cells.iter().find(|c| c.id == target.id)
                            && live_cell.revision >= target.revision
                        {
                            if live_cell.kind != CellKind::Sql {
                                self.pending_sql_connections.remove(&target.id);
                                bail!(
                                    "This cell is no longer a SQL cell; review the latest cell before running."
                                );
                            }
                            if live_cell.revision > target.revision {
                                self.conflict = Some(Target::from(live_cell));
                                bail!(
                                    "This SQL cell changed in another editor; review the latest cell (:ours, :theirs, or :keep) before applying its SQL connection or running."
                                );
                            }
                        }
                        // Use authoritative SQL result metadata from `target` (same revision as
                        // `target.revision`) so a lagged stream never overwrites a newer `sql_into`.
                        let sql_into = target.sql_into.clone();
                        let updated = self.configure_sql_cell_connection_by_id(
                            &target.id,
                            target.revision,
                            sql_into,
                            &desired_conn,
                            request_id,
                        )?;
                        let id = updated.id.clone();
                        let rev = updated.revision;
                        self.target = Some(Target::from(&updated));
                        break PublishOutcome {
                            id: Some(id.clone()),
                            expect_cell_rev: Some((id, rev)),
                            mutated_seq: Some(before_seq),
                            is_markdown_submit: false,
                        };
                    }
                    let Some(request_id) = request_id else {
                        break PublishOutcome {
                            id: Some(target.id),
                            expect_cell_rev: None,
                            mutated_seq: None,
                            is_markdown_submit,
                        };
                    };
                    Request::Run {
                        cell: target.id,
                        revision: target.revision,
                        request_id,
                    }
                } else {
                    let run_id = if let Some(desired_conn) = pending_for_target {
                        pending_sql_conn = Some(desired_conn);
                        deferred_sql_run_id = request_id;
                        None
                    } else {
                        request_id
                    };
                    Request::Edit {
                        cell: target.id,
                        revision: target.revision,
                        source: source.clone(),
                        run: run_id,
                    }
                }
            } else {
                if source.trim().is_empty() {
                    return Ok(None);
                }
                let run_id = if kind == CellKind::Sql && self.default_sql_connection != "local" {
                    pending_sql_conn = Some(self.default_sql_connection.clone());
                    deferred_sql_run_id = request_id;
                    None
                } else {
                    request_id
                };
                Request::Add {
                    kind,
                    source: source.clone(),
                    index: self.insert_at,
                    run: run_id,
                }
            };

            let mutated_cell = matches!(request, Request::Add { .. } | Request::Edit { .. });
            let action = Action::for_request(&request);
            match self.request_raw(request) {
                Ok(Reply::Cell(mut cell)) => {
                    self.target = Some(Target::from(&cell));
                    self.insert_at = None;
                    if cell.kind == CellKind::Sql
                        && let Some(desired_conn) = pending_sql_conn
                    {
                        match self.configure_sql_cell_connection(
                            cell.clone(),
                            &desired_conn,
                            deferred_sql_run_id,
                        ) {
                            Ok(updated) => cell = updated,
                            Err(error) => {
                                if let Some(screen) = screen.as_deref_mut() {
                                    let _ = self.sync_stream_until(
                                        screen,
                                        Duration::from_millis(250),
                                        |nb| nb.cells.iter().any(|c| c.id == cell.id),
                                    );
                                }
                                return Err(error);
                            }
                        }
                    }
                    let id = cell.id.clone();
                    let rev = cell.revision;
                    let md_submit = run && cell.kind == CellKind::Markdown;
                    self.target = Some(Target::from(&cell));
                    break PublishOutcome {
                        id: Some(id.clone()),
                        expect_cell_rev: Some((id, rev)),
                        mutated_seq: Some(before_seq),
                        is_markdown_submit: md_submit,
                    };
                }
                Ok(Reply::Run(run_reply)) => {
                    let expect_cell_rev = if mutated_cell
                        && let (Some(cid), Some(rev)) = (run_reply.cell.clone(), run_reply.revision)
                    {
                        let (sql_connection, sql_into) = self
                            .target
                            .as_ref()
                            .filter(|t| t.id == cid)
                            .map(|t| (t.sql_connection.clone(), t.sql_into.clone()))
                            .unwrap_or((None, None));
                        self.target = Some(Target {
                            id: cid.clone(),
                            kind,
                            revision: rev,
                            base: run_reply.source,
                            sql_connection,
                            sql_into,
                        });
                        self.insert_at = None;
                        Some((cid, rev))
                    } else {
                        None
                    };
                    break PublishOutcome {
                        id: run_reply.cell,
                        expect_cell_rev,
                        mutated_seq: Some(before_seq),
                        is_markdown_submit: false,
                    };
                }
                Ok(_) => bail!("Could not confirm the cell edit."),
                Err(error)
                    if attempt == 0
                        && is_cause(&error, ErrorCause::CellChanged)
                        && self.target.is_some() =>
                {
                    attempt += 1;
                    let target = self.target.clone().expect("target checked");
                    match self.request_raw(Request::GetCell {
                        id: target.id.clone(),
                    }) {
                        Ok(Reply::Cell(cell)) => {
                            let published = Target::from(&cell);
                            self.resolve_target_merge(&target, source, published, run)?;
                        }
                        _ => bail!(
                            "This cell was deleted. Use :keep to copy your draft into a new cell."
                        ),
                    }
                }
                Err(error) => return Err(anyhow!(action.message(&error))),
            }
        };
        Ok(Some(result))
    }

    fn prepare_and_submit_publish(
        &mut self,
        run: bool,
        screen: Option<&mut InlineScreen>,
    ) -> Result<Option<PublishOutcome>> {
        let mut source = self.editor.source();
        let expected = self.target.clone();
        if let Some(target) = &expected {
            let published = match self.cells.iter().find(|cell| cell.id == target.id) {
                Some(cell) if cell.revision >= target.revision => Target::from(cell),
                Some(_) => {
                    // Cached stream state lagged behind our already-validated `target.revision`.
                    // Refresh authoritative server state via `GetCell` (or retain `target` if the
                    // server still matches `target.revision`) so a delayed stream never triggers a
                    // false conflict against an older cached revision.
                    match self.request_raw(Request::GetCell {
                        id: target.id.clone(),
                    }) {
                        Ok(Reply::Cell(cell)) => Target::from(&cell),
                        Err(error)
                            if error
                                .downcast_ref::<SessionRefusal>()
                                .is_some_and(|r| r.code == "not_found") =>
                        {
                            bail!(
                                "This cell was deleted. Use :keep to copy your draft into a new cell."
                            );
                        }
                        _ => target.clone(),
                    }
                }
                None => match self.request_raw(Request::GetCell {
                    id: target.id.clone(),
                }) {
                    Ok(Reply::Cell(cell)) => Target::from(&cell),
                    _ => bail!(
                        "This cell was deleted. Use :keep to copy your draft into a new cell."
                    ),
                },
            };
            if published.revision > target.revision {
                self.resolve_target_merge(target, &mut source, published, run)?;
            }
        }
        self.submit_publish_requests(run, &mut source, screen)
    }

    fn reconcile_target_after_publish_stream(&mut self, id: Option<&str>) {
        let Some(cid) = id else {
            return;
        };
        let Some(cell) = self.cells.iter().find(|cell| cell.id == cid).cloned() else {
            return;
        };
        match self.target.as_ref() {
            Some(target) if target.id == cid => {
                if cell.revision <= target.revision {
                    // Retain the exact validated revision and base from our RPC reply
                    // (never regress if stream lagged behind).
                    return;
                }
                // Stream delivered a newer revision (`cell.revision > target.revision`) from a
                // concurrent mutation (e.g., another editor merged or edited this cell) before
                // post-publish stream sync completed.
                if cell.source == target.base && cell.kind == target.kind {
                    if !self.pending_sql_connections.contains_key(cid) {
                        self.target = Some(Target::from(&cell));
                    }
                    return;
                }
                // Source or kind changed concurrently! NEVER blindly bump `target.revision`
                // while retaining the old editor buffer text (the next save would send an Edit
                // at the newer revision and erase the concurrent edit/merge!). Retain the exact
                // validated target revision/base and record the conflict for explicit resolution.
                self.conflict = Some(Target::from(&cell));
            }
            Some(_) => {}
            None => {
                if self.editor.source() == cell.source {
                    self.target = Some(Target::from(&cell));
                }
            }
        }
    }

    fn publish(&mut self, run: bool, screen: &mut InlineScreen) -> Result<Option<String>> {
        self.publish_with_screen(run, Some(screen))
    }

    fn publish_with_screen(
        &mut self,
        run: bool,
        mut screen: Option<&mut InlineScreen>,
    ) -> Result<Option<String>> {
        self.drain_stream_opt(screen.as_deref_mut())?;
        let Some(PublishOutcome {
            id,
            expect_cell_rev,
            mutated_seq,
            is_markdown_submit,
        }) = self.prepare_and_submit_publish(run, screen.as_deref_mut())?
        else {
            self.send_draft()?;
            return Ok(None);
        };

        if let Some(before_seq) = mutated_seq {
            self.sync_stream_until_opt(screen.as_deref_mut(), Duration::from_millis(250), |nb| {
                if nb.cursor.sequence <= before_seq {
                    return false;
                }
                if let Some((ref cid, rev)) = expect_cell_rev {
                    nb.cells
                        .iter()
                        .any(|cell| cell.id == *cid && cell.revision >= rev)
                } else {
                    true
                }
            })?;
        }
        self.reconcile_target_after_publish_stream(id.as_deref());
        self.send_draft()?;

        if is_markdown_submit
            && let Some(ref cid) = id
            && let Some(screen) = screen
        {
            self.print_markdown_cell(cid, screen)?;
        }
        Ok(id)
    }

    fn print_markdown_cell(&mut self, cell_id: &str, screen: &mut InlineScreen) -> Result<()> {
        let Some((index, cell)) = self
            .cells
            .iter()
            .enumerate()
            .find(|(_, c)| c.id == cell_id)
            .map(|(i, c)| (i, c.clone()))
        else {
            return Ok(());
        };
        let mut lines = Vec::new();
        self.push_cell_separator(&mut lines);
        lines.push(Line::styled(
            format!("Md [{}]", index + 1),
            style_markdown_header(),
        ));
        lines.extend(highlight::render_markdown_lines(
            &cell.source,
            color_enabled(),
        ));
        self.emit_lines(screen, lines)
    }

    fn save(
        &mut self,
        path: Option<PathBuf>,
        overwrite: bool,
        strip_outputs: bool,
        screen: &mut InlineScreen,
    ) -> Result<()> {
        let path = path.as_deref().map(std::path::absolute).transpose()?;
        self.publish(false, screen)?;
        self.drain_stream(screen)?;
        let mut attempts = 0;
        let (revision, saved_path, drafts) = loop {
            let request = Request::Save {
                revision: self.state.revision,
                path: path.clone(),
                overwrite,
                strip_outputs,
            };
            let action = Action::for_request(&request);
            match self.request_raw(request) {
                Ok(Reply::Saved {
                    revision,
                    path,
                    drafts,
                }) => break (revision, path, drafts),
                Ok(_) => bail!("Could not confirm the save. Keep the notebook open."),
                Err(error) if attempts == 0 && is_cause(&error, ErrorCause::NotebookChanged) => {
                    attempts += 1;
                    let before_seq = self.cursor.sequence;
                    self.sync_stream_until(screen, Duration::from_millis(150), |nb| {
                        nb.cursor.sequence > before_seq
                    })?;
                }
                Err(error) => return Err(anyhow!(action.message(&error))),
            }
        };
        self.state.revision = revision;
        self.state.saved_revision = revision;
        self.state.path = Some(saved_path.clone());
        self.state.drafts = drafts;
        let label = if strip_outputs {
            "Saved clean"
        } else {
            "Saved"
        };
        self.notice = format!(
            "{label} {}",
            saved_path.file_name().unwrap_or_default().to_string_lossy()
        );
        Ok(())
    }

    fn export_ipynb(
        &mut self,
        argument: &str,
        force: bool,
        screen: &mut InlineScreen,
    ) -> Result<()> {
        let Some(notebook_path) = self.state.path.clone() else {
            bail!("Save the notebook first with /save <path.tb> before exporting.");
        };
        if self.dirty() || self.draft().is_some() || !notebook_path.is_file() {
            self.save(None, false, false, screen)?;
        }
        let destination = (!argument.is_empty()).then(|| PathBuf::from(argument));
        let report = export::export_file(&notebook_path, destination.as_deref(), None, force)?;
        self.notice = format!(
            "Exported {} ({} cells)",
            report
                .path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy(),
            report.cells
        );
        Ok(())
    }

    fn require_close(&self) -> Result<()> {
        ensure!(self.draft().is_none(), "Unsaved draft. Use :w or :q!.");
        if self.state.lifetime == Lifetime::Editor && self.state.editor_count <= 1 {
            ensure!(!self.dirty(), "Unsaved changes. Use :w or :q!.");
            ensure!(
                self.state.recovered_drafts.is_empty(),
                "Recovered drafts are available. Use :draft or :q!."
            );
            let active = self.state.active.is_some();
            let waiting = self.state.pending.len();
            ensure!(
                !active && waiting == 0,
                "{} active · {waiting} waiting. Use :q! to close and end work if no editor remains.",
                usize::from(active)
            );
        }
        Ok(())
    }

    fn activate_recovered(&mut self) -> Result<()> {
        let Some(draft) = self.state.recovered_drafts.first().cloned() else {
            self.focus = Focus::Input;
            self.notice = "No recovered drafts".into();
            return Ok(());
        };
        let matched_cell = draft
            .cell
            .as_ref()
            .and_then(|id| self.cells.iter().find(|cell| cell.id == *id));
        let kind = matched_cell.map_or(CellKind::Code, |cell| cell.kind);
        let sql_connection = matched_cell.and_then(|cell| cell.sql_connection.clone());
        let sql_into = matched_cell.and_then(|cell| cell.sql_into.clone());
        self.target = draft
            .cell
            .zip(draft.base_revision)
            .map(|(id, revision)| Target {
                id,
                kind,
                revision,
                base: draft.base,
                sql_connection,
                sql_into,
            });
        self.draft_kind = kind;
        self.editor = Editor::new(&draft.source, true);
        self.focus = Focus::Input;
        self.notice = "Recovered draft".into();
        self.send_draft()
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

    fn set_cell_kind(&mut self, kind: CellKind, screen: &mut InlineScreen) -> Result<()> {
        self.set_cell_kind_with_screen(kind, Some(screen))
    }

    fn set_cell_kind_with_screen(
        &mut self,
        kind: CellKind,
        mut screen: Option<&mut InlineScreen>,
    ) -> Result<()> {
        let label = match kind {
            CellKind::Code => "Code",
            CellKind::Markdown => "Markdown",
            CellKind::Sql => "SQL",
        };
        if let Some(target) = self.target.clone() {
            if self.conflict.is_some() {
                bail!(
                    "Cell changed in another editor. Choose :ours for your edits, :theirs for the latest code, or :keep for a new cell before changing the cell type."
                );
            }
            if target.kind == kind {
                self.notice = format!("Already a {label} cell");
                return Ok(());
            }
            if matches!(self.focus, Focus::Input) {
                self.publish_with_screen(false, screen.as_deref_mut())?;
            } else {
                self.drain_stream_opt(screen.as_deref_mut())?;
            }
            if self.conflict.is_some() {
                bail!(
                    "Cell changed in another editor. Choose :ours for your edits, :theirs for the latest code, or :keep for a new cell before changing the cell type."
                );
            }
            let validated_target = self
                .target
                .clone()
                .ok_or_else(|| anyhow!("The selected cell is no longer available."))?;
            if validated_target.kind == kind {
                self.notice = format!("Already a {label} cell");
                return Ok(());
            }
            if matches!(self.focus, Focus::Input) && self.editor.source() != validated_target.base {
                bail!(
                    "Cell edits could not be confirmed before changing the cell type. Save or resolve conflicts first."
                );
            }
            let live_target = match self
                .cells
                .iter()
                .find(|cell| cell.id == validated_target.id)
            {
                Some(cell) if cell.revision >= validated_target.revision => Target::from(cell),
                _ => match self.request_raw(Request::GetCell {
                    id: validated_target.id.clone(),
                }) {
                    Ok(Reply::Cell(cell)) => Target::from(&cell),
                    _ => bail!("The selected cell is no longer available."),
                },
            };
            if live_target.revision != validated_target.revision
                || live_target.base != validated_target.base
                || live_target.kind != validated_target.kind
            {
                if live_target.kind != CellKind::Sql {
                    self.pending_sql_connections.remove(&validated_target.id);
                }
                // Record ANY divergence (including metadata-only revision bumps such as a
                // remote SQL connection/result-var change) as a real `self.conflict` so `:ours`
                // and `:theirs` execute cleanly instead of failing with `No edit conflict`!
                self.conflict = Some(live_target);
                bail!(
                    "Cell changed in another editor. Choose :ours for your edits, :theirs for the latest code, or :keep for a new cell before changing the cell type."
                );
            }
            let before_seq = self.cursor.sequence;
            let set_kind_req = Request::SetCellKind {
                cell: validated_target.id.clone(),
                revision: validated_target.revision,
                kind,
            };
            let set_kind_action = Action::for_request(&set_kind_req);
            let mut updated = match self.request_raw(set_kind_req) {
                Ok(Reply::Cell(updated)) => updated,
                Ok(_) => bail!("Could not change the cell type."),
                Err(error) if is_cause(&error, ErrorCause::CellChanged) => {
                    if let Ok(Reply::Cell(current)) = self.request_raw(Request::GetCell {
                        id: validated_target.id.clone(),
                    }) {
                        if current.kind != CellKind::Sql {
                            self.pending_sql_connections.remove(&validated_target.id);
                        }
                        self.conflict = Some(Target::from(&current));
                    }
                    bail!(
                        "Cell changed in another editor. Choose :ours for your edits, :theirs for the latest code, or :keep for a new cell before changing the cell type."
                    );
                }
                Err(error) => return Err(anyhow!(set_kind_action.message(&error))),
            };
            if updated.kind != CellKind::Sql {
                self.pending_sql_connections.remove(&updated.id);
            }
            self.adopt_target_cell(&updated);
            if kind == CellKind::Sql
                && updated.sql_connection.is_none()
                && self.default_sql_connection != "local"
            {
                let desired_conn = self.default_sql_connection.clone();
                match self.configure_sql_cell_connection(updated.clone(), &desired_conn, None) {
                    Ok(with_conn) => {
                        updated = with_conn;
                        self.adopt_target_cell(&updated);
                    }
                    Err(error) => {
                        let _ = self.sync_stream_until_opt(
                            screen.as_deref_mut(),
                            Duration::from_millis(250),
                            |nb| {
                                nb.cursor.sequence > before_seq
                                    && nb.cells.iter().any(|c| {
                                        c.id == updated.id && c.revision >= updated.revision
                                    })
                            },
                        );
                        self.reconcile_target_after_publish_stream(Some(&updated.id));
                        return Err(error);
                    }
                }
            }
            self.sync_stream_until_opt(screen, Duration::from_millis(250), |nb| {
                nb.cursor.sequence > before_seq
                    && nb
                        .cells
                        .iter()
                        .any(|c| c.id == updated.id && c.revision >= updated.revision)
            })?;
            self.reconcile_target_after_publish_stream(Some(&updated.id));
            self.send_draft()?;
            self.notice = format!("Switched to {label} cell");
        } else {
            self.draft_kind = kind;
            self.notice = format!("New {label} cell");
        }
        Ok(())
    }

    fn connect_sql(&mut self, argument: &str, screen: &mut InlineScreen) -> Result<()> {
        self.connect_sql_apply(argument, Some(screen))
    }

    fn connect_sql_apply(
        &mut self,
        argument: &str,
        screen: Option<&mut InlineScreen>,
    ) -> Result<()> {
        let name = argument.trim();
        if name.is_empty() {
            self.notice = format!("Active SQL connection: {}", self.default_sql_connection);
            return Ok(());
        }
        let Reply::Connections(conns) = self.request(Request::Connections)? else {
            bail!("Could not load SQL connections.");
        };
        if !conns.iter().any(|c| c.name == name) {
            let names: Vec<&str> = conns.iter().map(|c| c.name.as_str()).collect();
            bail!(
                "Unknown SQL connection '{name}'. Available: {}",
                names.join(", ")
            );
        }
        if let Some(target) = self.target.clone() {
            if self.conflict.as_ref().is_some_and(|c| c.id == target.id) {
                bail!(
                    "This SQL cell changed in another editor before its SQL connection could be applied; review the latest cell (:ours, :theirs, or :keep) before changing its SQL connection."
                );
            }
            let live = self.cells.iter().find(|c| c.id == target.id).cloned();
            if let Some(live) = live.as_ref()
                && ((live.revision > target.revision)
                    || (live.revision == target.revision
                        && (live.source != target.base || live.kind != target.kind)))
            {
                if live.kind != CellKind::Sql {
                    self.pending_sql_connections.remove(&target.id);
                }
                self.conflict = Some(Target::from(live));
                bail!(
                    "This SQL cell changed in another editor before its SQL connection could be applied; review the latest cell (:ours, :theirs, or :keep) before changing its SQL connection."
                );
            }
            self.default_sql_connection = name.to_owned();
            if target.kind == CellKind::Sql {
                // Always take `sql_into` from the authoritative `target` revision rather than a
                // potentially lagged stream frame (`live.revision < target.revision`)!
                let sql_into = target.sql_into.clone();
                let before_seq = self.cursor.sequence;
                self.configure_sql_cell_connection_by_id(
                    &target.id,
                    target.revision,
                    sql_into,
                    name,
                    None,
                )?;
                if let Some(screen) = screen {
                    self.sync_stream_until(screen, Duration::from_millis(250), |nb| {
                        nb.cursor.sequence > before_seq
                    })?;
                }
                self.reconcile_target_after_publish_stream(Some(&target.id));
            }
        } else {
            self.default_sql_connection = name.to_owned();
            if let Some(cell) = self
                .current_cell_for_op()
                .filter(|c| c.kind == CellKind::Sql)
            {
                let before_seq = self.cursor.sequence;
                self.configure_sql_cell_connection_by_id(
                    &cell.id,
                    cell.revision,
                    cell.sql_into.clone(),
                    name,
                    None,
                )?;
                if let Some(screen) = screen {
                    self.sync_stream_until(screen, Duration::from_millis(250), |nb| {
                        nb.cursor.sequence > before_seq
                    })?;
                }
            }
        }
        self.notice = format!("SQL connection: {name}");
        Ok(())
    }

    fn show_connections(&mut self, screen: &mut InlineScreen) -> Result<()> {
        let Reply::Connections(conns) = self.request(Request::Connections)? else {
            bail!("Could not load SQL connections.");
        };
        let mut lines = vec![Line::styled("SQL Connections", style_emphasis())];
        for conn in &conns {
            let active = conn.name == self.default_sql_connection;
            let marker = if active { "●" } else { "○" };
            let detail = if conn.detail.is_empty() {
                String::new()
            } else {
                format!("  {}", visible_text(&conn.detail))
            };
            lines.push(Line::from(vec![
                Span::styled(
                    format!("  {marker} "),
                    if active { style_green() } else { style_muted() },
                ),
                Span::styled(
                    visible_text(&conn.name),
                    if active {
                        style_action().add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    },
                ),
                Span::styled(format!(" ({})", conn.kind), style_muted()),
                Span::styled(detail, style_muted()),
            ]));
        }
        self.emit_command_lines(screen, lines)?;
        self.notice = format!(
            "{} SQL connection{}",
            conns.len(),
            if conns.len() == 1 { "" } else { "s" }
        );
        Ok(())
    }

    fn show_schema(&mut self, argument: &str, screen: &mut InlineScreen) -> Result<()> {
        let mut refresh = false;
        let mut filter: Option<String> = None;
        for token in argument.split_whitespace() {
            if token == "--refresh" || token == "-r" {
                refresh = true;
            } else if filter.is_none() {
                filter = Some(token.to_owned());
            }
        }
        let connection = self.default_sql_connection.clone();
        let Reply::Schema(schema) = self.request(Request::IntrospectSchema {
            connection,
            refresh,
        })?
        else {
            bail!("Could not inspect SQL schema.");
        };
        let matched: Vec<_> = if let Some(ref needle) = filter {
            let lower = needle.to_ascii_lowercase();
            let exact: Vec<_> = schema
                .tables
                .iter()
                .filter(|t| t.name.to_ascii_lowercase() == lower)
                .collect();
            if !exact.is_empty() {
                exact
            } else {
                schema
                    .tables
                    .iter()
                    .filter(|t| t.name.to_ascii_lowercase().contains(&lower))
                    .collect()
            }
        } else {
            schema.tables.iter().collect()
        };

        let mut lines = vec![Line::styled(
            format!(
                "Schema · {} ({} table{})",
                visible_text(&schema.connection),
                matched.len(),
                if matched.len() == 1 { "" } else { "s" }
            ),
            style_emphasis(),
        )];
        if matched.is_empty() {
            let msg = match filter {
                Some(ref name) => format!("  No tables matching '{}'", visible_text(name)),
                None => "  No tables found".into(),
            };
            lines.push(Line::styled(msg, style_muted()));
        } else {
            for table in &matched {
                lines.push(Line::styled(
                    format!("  {}", visible_text(&table.name)),
                    style_action().add_modifier(Modifier::BOLD),
                ));
                for col in &table.columns {
                    lines.push(Line::from(vec![
                        Span::raw("    "),
                        Span::styled(visible_text(&col.name), Style::default()),
                        Span::styled(": ", style_muted()),
                        Span::styled(visible_text(&col.dtype), style_muted()),
                    ]));
                }
            }
        }
        self.emit_command_lines(screen, lines)?;
        self.notice = format!(
            "Schema: {} ({} table{})",
            schema.connection,
            matched.len(),
            if matched.len() == 1 { "" } else { "s" }
        );
        Ok(())
    }

    fn toggle_or_insert_sql(&mut self, arg: &str, screen: &mut InlineScreen) -> Result<()> {
        let trimmed = arg.trim();
        if trimmed.eq_ignore_ascii_case("new") || trimmed.eq_ignore_ascii_case("insert") {
            let pos = self
                .current_cell_for_op()
                .and_then(|c| self.cells.iter().position(|x| x.id == c.id));
            if matches!(self.focus, Focus::Input) && self.draft().is_some() {
                self.publish(false, screen)?;
            }
            self.activate(None, true, pos.map(|index| index + 1));
            self.draft_kind = CellKind::Sql;
            self.notice = format!("New SQL cell (@{})", self.default_sql_connection);
            return Ok(());
        }
        if !trimmed.is_empty() {
            self.connect_sql(trimmed, screen)?;
            self.set_cell_kind(CellKind::Sql, screen)?;
            return Ok(());
        }
        if self.active_kind() == CellKind::Sql {
            self.set_cell_kind(CellKind::Code, screen)
        } else {
            self.set_cell_kind(CellKind::Sql, screen)
        }
    }

    fn refresh_missing_cell_previews(&mut self) {
        let missing: Vec<(String, OutputRange)> = self
            .cells
            .iter()
            .filter(|cell| cell.outputs.count > 0 && !self.cell_previews.contains_key(&cell.id))
            .map(|cell| (cell.id.clone(), cell.outputs.clone()))
            .collect();
        for (cell_id, range) in missing {
            let mut last_preview = None;
            for idx in 0..range.count {
                if let Ok(item) = self.client.fetch_output(&range, idx)
                    && let Some(summary) = output::summarize_output(&item)
                {
                    last_preview = Some(summary);
                }
            }
            if let Some(summary) = last_preview {
                self.cell_previews.insert(cell_id, summary);
            }
        }
    }

    fn toggle_view(&mut self, screen: &mut InlineScreen) -> Result<()> {
        match self.view_mode {
            ViewMode::Repl => {
                self.refresh_missing_cell_previews();
                let keep_editing =
                    self.draft().is_some() || !self.editor.source().trim().is_empty();
                if matches!(self.focus, Focus::Input) && !keep_editing && !self.cells.is_empty() {
                    let selected = self
                        .target
                        .as_ref()
                        .map(|t| t.id.clone())
                        .or_else(|| self.cells.last().map(|c| c.id.clone()));
                    self.navigate(selected);
                }
                self.view_mode = ViewMode::Overview;
                self.overview_output.clear();
                screen.enter_overview()?;
                self.notice = "Overview · Ctrl+G for REPL".into();
            }
            ViewMode::Overview => {
                self.view_mode = ViewMode::Repl;
                self.overview_output.clear();
                if matches!(self.focus, Focus::Cells { .. }) {
                    // Return cleanly to the bottom-up REPL composer without losing any active draft.
                    if self.draft().is_none() {
                        self.activate(None, true, None);
                    } else {
                        self.focus = Focus::Input;
                    }
                }
                let (term_w, term_h) = screen.size();
                let desired = desired_viewport_height(self, term_w, term_h);
                screen.leave_overview(desired)?;
                let buffered = std::mem::take(&mut self.pending_scrollback);
                if !buffered.is_empty() {
                    screen.insert_before(buffered)?;
                    self.has_scrollback = true;
                }
                self.notice = "REPL · Ctrl+G for Overview".into();
            }
        }
        Ok(())
    }

    fn move_current_cell(
        &mut self,
        target_move: MoveTarget,
        screen: &mut InlineScreen,
    ) -> Result<()> {
        let cell = self
            .current_cell_for_op()
            .ok_or_else(|| anyhow!("Select a cell first (Ctrl+D or Up) to move it."))?;
        let Some(pos) = self.cells.iter().position(|c| c.id == cell.id) else {
            bail!("Cell not found.");
        };
        let len = self.cells.len();
        let (dest, wire_target) = match target_move {
            MoveTarget::Up => {
                if pos == 0 {
                    self.notice = "Already at top".into();
                    return Ok(());
                }
                (pos - 1, MoveTarget::Up)
            }
            MoveTarget::Down => {
                if pos + 1 >= len {
                    self.notice = "Already at bottom".into();
                    return Ok(());
                }
                (pos + 1, MoveTarget::Down)
            }
            MoveTarget::Index { index } => {
                let clamped = index.min(len.saturating_sub(1));
                if clamped == pos {
                    self.notice = format!("Already at Cell {}", pos + 1);
                    return Ok(());
                }
                (clamped, MoveTarget::Index { index: clamped })
            }
        };
        let before_seq = self.cursor.sequence;
        self.request(Request::MoveCell {
            cell: cell.id.clone(),
            revision: cell.revision,
            target: wire_target,
        })?;
        self.sync_stream_until(screen, Duration::from_millis(250), |nb| {
            nb.cursor.sequence > before_seq
        })?;
        if matches!(self.focus, Focus::Cells { .. }) {
            self.navigate(Some(cell.id));
        }
        self.notice = format!("Moved to Cell {}", dest + 1);
        Ok(())
    }

    fn duplicate_current_cell(&mut self, screen: &mut InlineScreen) -> Result<()> {
        if matches!(self.focus, Focus::Input) && self.target.is_some() {
            self.publish(false, screen)?;
        }
        let cell = self
            .current_cell_for_op()
            .ok_or_else(|| anyhow!("Select a cell first to duplicate it."))?;
        let before_seq = self.cursor.sequence;
        let Reply::Cell(copy) = self.request(Request::DuplicateCell {
            cell: cell.id,
            revision: cell.revision,
        })?
        else {
            bail!("Could not duplicate cell.");
        };
        self.sync_stream_until(screen, Duration::from_millis(250), |nb| {
            nb.cursor.sequence > before_seq && nb.cells.iter().any(|c| c.id == copy.id)
        })?;
        if matches!(self.focus, Focus::Cells { .. }) {
            self.navigate(Some(copy.id));
        } else {
            self.activate(Some(Target::from(&copy)), true, None);
        }
        self.notice = "Duplicated cell".into();
        Ok(())
    }

    fn delete_current_cell(&mut self, screen: &mut InlineScreen) -> Result<()> {
        let cell = self
            .current_cell_for_op()
            .ok_or_else(|| anyhow!("No cell selected to delete."))?;
        let pos = self.cells.iter().position(|c| c.id == cell.id).unwrap_or(0);
        let before_seq = self.cursor.sequence;
        self.request(Request::Delete {
            cell: cell.id.clone(),
            revision: cell.revision,
        })?;
        self.sync_stream_until(screen, Duration::from_millis(250), |nb| {
            nb.cursor.sequence > before_seq && !nb.cells.iter().any(|c| c.id == cell.id)
        })?;
        if matches!(self.focus, Focus::Cells { .. }) {
            let next_id = self
                .cells
                .get(pos.min(self.cells.len().saturating_sub(1)))
                .map(|c| c.id.clone());
            self.navigate(next_id);
        } else {
            self.activate(None, true, None);
        }
        self.notice = "Deleted cell".into();
        Ok(())
    }

    fn clear_outputs(&mut self, cell: Option<String>, screen: &mut InlineScreen) -> Result<()> {
        let before_seq = self.cursor.sequence;
        let single = cell.is_some();
        self.request(Request::ClearOutputs { cell: cell.clone() })?;
        self.sync_stream_until(screen, Duration::from_millis(250), |nb| {
            nb.cursor.sequence > before_seq
        })?;
        if let Some(id) = cell {
            self.cell_previews.remove(&id);
        } else {
            self.cell_previews.clear();
        }
        self.notice = if single {
            "Cleared cell outputs".into()
        } else {
            "Cleared all outputs".into()
        };
        Ok(())
    }

    fn restart_kernel(&mut self, python: Option<PathBuf>, screen: &mut InlineScreen) -> Result<()> {
        let python = python.as_deref().map(std::path::absolute).transpose()?;
        let before_seq = self.cursor.sequence;
        self.request(Request::RestartKernel { python })?;
        self.sync_stream_until(screen, Duration::from_millis(400), |nb| {
            nb.cursor.sequence > before_seq
        })?;
        let mut lines = Vec::new();
        self.push_cell_separator(&mut lines);
        lines.push(Line::styled("── Kernel restarted ──", style_muted()));
        self.emit_lines(screen, lines)?;
        self.notice = "Kernel restarted".into();
        Ok(())
    }

    fn switch_colab_backend(&mut self, arg: &str, screen: &mut InlineScreen) -> Result<()> {
        let trimmed = arg.trim();
        let target = if trimmed.eq_ignore_ascii_case("local") {
            turbobook::colab::KernelTarget::Local { python: None }
        } else if trimmed.starts_with("runtimes/") {
            turbobook::colab::KernelTarget::ColabExisting {
                runtime_name: trimmed.to_owned(),
            }
        } else {
            let mut high_mem = false;
            let mut accel = "cpu";
            for token in trimmed.split_whitespace() {
                if token.eq_ignore_ascii_case("high-ram")
                    || token.eq_ignore_ascii_case("highmem")
                    || token.eq_ignore_ascii_case("--high-mem")
                {
                    high_mem = true;
                } else {
                    accel = token;
                }
            }
            let spec = turbobook::colab::parse_accelerator_spec(accel, high_mem)?;
            turbobook::colab::KernelTarget::ColabNew {
                variant: spec.variant,
                accelerator: spec.accelerator,
                shape: spec.shape,
            }
        };
        let before_seq = self.cursor.sequence;
        let Reply::Snapshot(snapshot) = self.request(Request::SwitchBackend { target })? else {
            bail!("Could not switch kernel backend.");
        };
        self.sync_stream_until(screen, Duration::from_millis(400), |nb| {
            nb.cursor.sequence > before_seq
        })?;
        let label = snapshot
            .backend
            .display_label()
            .unwrap_or_else(|| python_label(&snapshot.python));
        let mut lines = Vec::new();
        self.push_cell_separator(&mut lines);
        lines.push(Line::styled(
            format!("── Switched kernel to {label} ──"),
            style_action(),
        ));
        self.emit_lines(screen, lines)?;
        self.notice = format!("Kernel: {label}");
        Ok(())
    }

    fn show_colab_status(&mut self, screen: &mut InlineScreen) -> Result<()> {
        let py = (!self.state.python.as_os_str().is_empty()).then_some(self.state.python.as_path());
        let auth = turbobook::colab::auth_status(py)?;
        let backend_str = self
            .state
            .backend
            .display_label()
            .unwrap_or_else(|| format!("Local ({})", python_label(&self.state.python)));
        let auth_str = if auth.authenticated {
            format!(
                "authenticated ({})",
                auth.source.as_deref().unwrap_or("token")
            )
        } else {
            "not signed in".into()
        };
        let mut lines = Vec::new();
        self.push_cell_separator(&mut lines);
        lines.push(Line::styled(
            format!("Colab: {auth_str} · Kernel: {backend_str}"),
            style_action(),
        ));
        self.emit_lines(screen, lines)?;
        self.notice = format!("Colab: {auth_str}");
        Ok(())
    }

    fn stop_colab_runtime(&mut self, arg: &str, screen: &mut InlineScreen) -> Result<()> {
        let runtime_name = if !arg.trim().is_empty() {
            arg.trim().to_owned()
        } else if let Some(rt) = self.state.backend.runtime_name() {
            rt.to_owned()
        } else {
            bail!("Specify a Colab runtime name or attach to a Colab runtime first.");
        };
        let py = (!self.state.python.as_os_str().is_empty()).then_some(self.state.python.as_path());
        let deleted = turbobook::colab::delete_runtime(py, &runtime_name)?;
        if self.state.backend.runtime_name() == Some(deleted.as_str()) {
            let _ = self.request(Request::SwitchBackend {
                target: turbobook::colab::KernelTarget::Local { python: None },
            });
        }
        let mut lines = Vec::new();
        self.push_cell_separator(&mut lines);
        lines.push(Line::styled(
            format!("── Terminated Colab runtime {deleted} ──"),
            style_warning(),
        ));
        self.emit_lines(screen, lines)?;
        self.notice = format!("Terminated {deleted}");
        Ok(())
    }

    fn sync_drive(&mut self, arg: &str, screen: &mut InlineScreen) -> Result<()> {
        let low = arg.trim().to_ascii_lowercase();
        let pull = low == "pull";
        let force = low == "force";
        let before_seq = self.cursor.sequence;
        let Reply::DriveSynced(outcome) = self.request(Request::DriveSync {
            force,
            pull,
            discard_local: false,
            expected_revision: None,
            expected_draft_generation: None,
            expected_file_id: None,
            operation_id: None,
        })?
        else {
            bail!("Could not sync with Google Drive.");
        };
        self.sync_stream_until(screen, Duration::from_millis(400), |nb| {
            nb.cursor.sequence > before_seq
        })?;
        self.notice = if outcome.conflict {
            "Drive conflict: run :drive-sync pull or :drive-sync force".into()
        } else {
            format!("Google Drive: {} {}", outcome.action, outcome.drive.name)
        };
        Ok(())
    }

    fn build_checked_run_range_request(
        &self,
        scope: RunScope,
        cell: Option<String>,
        request_id: String,
    ) -> Result<Request> {
        let expected_cells = self.check_range_sql_connections(scope, cell.as_deref())?;
        Ok(Request::RunRange {
            scope,
            cell,
            request_id,
            expected_cells: Some(expected_cells),
        })
    }

    fn run_range(&mut self, scope: RunScope, screen: &mut InlineScreen) -> Result<()> {
        if matches!(self.focus, Focus::Input) && self.draft().is_some() {
            self.publish(false, screen)?;
        }
        self.drain_stream(screen)?;
        let cell = match scope {
            RunScope::All => None,
            RunScope::Above | RunScope::Below => Some(
                self.current_cell_for_op()
                    .or_else(|| self.cells.last().cloned())
                    .ok_or_else(|| anyhow!("No cells in this notebook."))?
                    .id,
            ),
        };
        let request_id = uuid::Uuid::new_v4().simple().to_string();
        let req = self.build_checked_run_range_request(scope, cell, request_id)?;
        let Reply::Runs(runs) = self.request(req)? else {
            bail!("Could not start cell runs.");
        };
        self.notice = if runs.is_empty() {
            "No code cells to run".into()
        } else if runs.len() == 1 {
            "Queued 1 cell".into()
        } else {
            format!("Queued {} cells", runs.len())
        };
        Ok(())
    }

    fn run_palette_command(
        &mut self,
        command: PaletteCommand,
        arg: &str,
        raw_query: &str,
        screen: &mut InlineScreen,
    ) -> Result<bool> {
        match command {
            PaletteCommand::Run => {
                if self.publish(true, screen)?.is_some() && matches!(self.focus, Focus::Input) {
                    self.activate(None, true, None);
                }
            }
            PaletteCommand::RunAll => self.run_range(RunScope::All, screen)?,
            PaletteCommand::RunAbove => self.run_range(RunScope::Above, screen)?,
            PaletteCommand::RunBelow => self.run_range(RunScope::Below, screen)?,
            PaletteCommand::Restart => {
                let python = (!arg.is_empty()).then(|| PathBuf::from(arg));
                self.restart_kernel(python, screen)?;
            }
            PaletteCommand::Colab => {
                self.switch_colab_backend(arg, screen)?;
            }
            PaletteCommand::DriveSync => {
                self.sync_drive(arg, screen)?;
            }
            PaletteCommand::ClearAll => self.clear_outputs(None, screen)?,
            PaletteCommand::ClearCell => {
                let cell = self
                    .current_cell_for_op()
                    .ok_or_else(|| anyhow!("Select a cell first to clear its outputs."))?;
                self.clear_outputs(Some(cell.id), screen)?;
            }
            PaletteCommand::Markdown => self.set_cell_kind(CellKind::Markdown, screen)?,
            PaletteCommand::Code => self.set_cell_kind(CellKind::Code, screen)?,
            PaletteCommand::Sql => self.toggle_or_insert_sql(arg, screen)?,
            PaletteCommand::Connect => self.connect_sql(arg, screen)?,
            PaletteCommand::Connections => self.show_connections(screen)?,
            PaletteCommand::Schema => self.show_schema(arg, screen)?,
            PaletteCommand::NewBelow => {
                let pos = self
                    .current_cell_for_op()
                    .and_then(|c| self.cells.iter().position(|x| x.id == c.id));
                if matches!(self.focus, Focus::Input) && self.draft().is_some() {
                    self.publish(false, screen)?;
                }
                self.activate(None, true, pos.map(|index| index + 1));
            }
            PaletteCommand::NewAbove => {
                let pos = self
                    .current_cell_for_op()
                    .and_then(|c| self.cells.iter().position(|x| x.id == c.id));
                if matches!(self.focus, Focus::Input) && self.draft().is_some() {
                    self.publish(false, screen)?;
                }
                self.activate(None, true, Some(pos.unwrap_or(0)));
            }
            PaletteCommand::Duplicate => self.duplicate_current_cell(screen)?,
            PaletteCommand::Move => {
                let (head, _) = palette::split_query(raw_query);
                let target_move = if head.eq_ignore_ascii_case("move-up")
                    || arg.eq_ignore_ascii_case("up")
                {
                    MoveTarget::Up
                } else if head.eq_ignore_ascii_case("move-down") || arg.eq_ignore_ascii_case("down")
                {
                    MoveTarget::Down
                } else if !arg.is_empty() {
                    let one_based: usize = arg
                        .parse()
                        .map_err(|_| anyhow!("Use /move up, /move down, or /move <number>."))?;
                    ensure!(one_based >= 1, "Cell numbers start at 1.");
                    MoveTarget::Index {
                        index: one_based - 1,
                    }
                } else {
                    let pos = self
                        .current_cell_for_op()
                        .and_then(|c| self.cells.iter().position(|x| x.id == c.id))
                        .unwrap_or(0);
                    if pos > 0 {
                        MoveTarget::Up
                    } else {
                        MoveTarget::Down
                    }
                };
                self.move_current_cell(target_move, screen)?;
            }
            PaletteCommand::Delete => self.delete_current_cell(screen)?,
            PaletteCommand::Save => {
                self.save(
                    (!arg.is_empty()).then(|| PathBuf::from(arg)),
                    false,
                    false,
                    screen,
                )?;
            }
            PaletteCommand::SaveOverwrite => {
                self.save(
                    (!arg.is_empty()).then(|| PathBuf::from(arg)),
                    true,
                    false,
                    screen,
                )?;
            }
            PaletteCommand::SaveClean => {
                self.save(
                    (!arg.is_empty()).then(|| PathBuf::from(arg)),
                    false,
                    true,
                    screen,
                )?;
            }
            PaletteCommand::Export => {
                let (path_arg, force) = if let Some(rest) = arg.strip_prefix("--force") {
                    (rest.trim(), true)
                } else if let Some(rest) = arg.strip_suffix("--force") {
                    (rest.trim(), true)
                } else {
                    (arg, false)
                };
                self.export_ipynb(path_arg, force, screen)?;
            }
            PaletteCommand::ToggleView => self.toggle_view(screen)?,
            PaletteCommand::Recent => return self.command("recent".into(), screen),
            PaletteCommand::History => return self.command("history".into(), screen),
            PaletteCommand::Queue => return self.command("queue".into(), screen),
            PaletteCommand::Resume => return self.command("resume".into(), screen),
            PaletteCommand::Help => return self.command("help".into(), screen),
            PaletteCommand::Quit => {
                let cmd = if arg == "!" { "q!" } else { "q" };
                return self.command(cmd.into(), screen);
            }
        }
        Ok(false)
    }

    fn command(&mut self, command: String, screen: &mut InlineScreen) -> Result<bool> {
        let (name, argument) = command
            .trim()
            .split_once(char::is_whitespace)
            .unwrap_or((command.trim(), ""));
        let argument = argument.trim();
        match name {
            "" => {}
            "w" | "w!" | "wq" | "wq!" => {
                let overwrite = name.ends_with('!');
                self.save(
                    (!argument.is_empty()).then(|| PathBuf::from(argument)),
                    overwrite,
                    false,
                    screen,
                )?;
                if name.starts_with("wq") {
                    self.require_close()?;
                    return Ok(true);
                }
            }
            "w-clean" | "w-clean!" | "wq-clean" | "wq-clean!" | "clean" | "save-clean" => {
                let overwrite = name.ends_with('!');
                self.save(
                    (!argument.is_empty()).then(|| PathBuf::from(argument)),
                    overwrite,
                    true,
                    screen,
                )?;
                if name.starts_with("wq") {
                    self.require_close()?;
                    return Ok(true);
                }
            }
            "q" => {
                self.drain_stream(screen)?;
                self.require_close()?;
                return Ok(true);
            }
            "q!" => {
                self.request(Request::CloseEditor { discard: true })?;
                return Ok(true);
            }
            "e" | "new" => {
                ensure!(name == "new" || !argument.is_empty(), "Use :e path.tb");
                self.drain_stream(screen)?;
                self.require_close()?;
                let path = (!argument.is_empty()).then(|| Path::new(argument));
                let mut notebook = Self::open(path, None)?;
                notebook.has_scrollback = self.has_scrollback;
                notebook.view_mode = self.view_mode;
                notebook.default_sql_connection = self.default_sql_connection.clone();
                if notebook.view_mode == ViewMode::Overview {
                    notebook.refresh_missing_cell_previews();
                    notebook.navigate(notebook.cells.last().map(|c| c.id.clone()));
                } else {
                    notebook.show_existing(screen)?;
                }
                std::mem::swap(self, &mut notebook);
            }
            "recent" => {
                let paths = client::recent()?;
                if paths.is_empty() {
                    self.notice = "No recent notebooks".into();
                } else {
                    self.focus = Focus::Recent { paths, index: 0 };
                }
            }
            "draft" => {
                ensure!(
                    self.draft().is_none(),
                    "Apply or discard your edits before opening recovered edits."
                );
                self.drain_stream(screen)?;
                self.activate_recovered()?;
            }
            "md" | "markdown" => {
                self.set_cell_kind(CellKind::Markdown, screen)?;
            }
            "code" => {
                self.set_cell_kind(CellKind::Code, screen)?;
            }
            "sql" => {
                self.toggle_or_insert_sql(argument, screen)?;
            }
            "connect" => {
                self.connect_sql(argument, screen)?;
            }
            "connections" => {
                self.show_connections(screen)?;
            }
            "schema" => {
                self.show_schema(argument, screen)?;
            }
            "overview" => {
                if self.view_mode != ViewMode::Overview {
                    self.toggle_view(screen)?;
                }
            }
            "repl" => {
                if self.view_mode != ViewMode::Repl {
                    self.toggle_view(screen)?;
                }
            }
            "restart" => {
                let python = (!argument.is_empty()).then(|| PathBuf::from(argument));
                self.restart_kernel(python, screen)?;
            }
            "colab" => {
                self.switch_colab_backend(argument, screen)?;
            }
            "colab-status" => {
                self.show_colab_status(screen)?;
            }
            "colab-stop" => {
                self.stop_colab_runtime(argument, screen)?;
            }
            "drive-sync" => {
                self.sync_drive(argument, screen)?;
            }
            "clear" => {
                self.clear_outputs(None, screen)?;
            }
            "export" | "export!" => {
                self.export_ipynb(argument, name.ends_with('!'), screen)?;
            }
            "history" => {
                self.drain_stream(screen)?;
                let colored = color_enabled();
                let mut lines = Vec::new();
                let numbers = cell_numbers(&self.cells);
                let ordered = self.run_order.clone();
                for (index, id) in ordered.iter().enumerate() {
                    let Some(run) = self.runs.get(id).cloned() else {
                        continue;
                    };
                    let label = run_label(
                        run.cell.as_deref(),
                        &run.actor,
                        &numbers,
                        self.attachment.id(),
                    );
                    let state = run.outcome.map_or_else(
                        || {
                            if run.started {
                                "running".into()
                            } else {
                                "waiting".into()
                            }
                        },
                        |outcome| format!("{outcome:?}").to_lowercase(),
                    );
                    let dur = run
                        .duration_ms
                        .map(|ms| format!(" · {}", output::format_duration(ms)))
                        .unwrap_or_default();
                    lines.push(Line::styled(
                        format!("#{} · {label} · {state}{dur}", index + 1),
                        style_emphasis(),
                    ));
                    lines.extend(highlight::highlight_python_lines(&run.source, colored));
                    for idx in 0..run.outputs.count {
                        if let Ok(item) = self.client.fetch_output(&run.outputs, idx) {
                            lines.extend(output_lines(&item, None, colored));
                        }
                    }
                }
                for (index, _) in self.state.unknown_runs.iter().enumerate() {
                    lines.push(Line::styled(
                        format!("Unconfirmed run {} · Unknown outcome", index + 1),
                        style_warning(),
                    ));
                }
                if lines.is_empty() {
                    lines.push(Line::raw("No runs in this session"));
                }
                self.emit_command_lines(screen, lines)?;
            }
            "queue" => {
                self.drain_stream(screen)?;
                let numbers = cell_numbers(&self.cells);
                let mut lines = Vec::new();
                if let Some(pause) = &self.state.pause {
                    lines.push(Line::styled(
                        format!("Queue paused · {}", pause_label(pause.reason)),
                        style_warning(),
                    ));
                }
                let pending: HashSet<_> = self.state.pending.iter().collect();
                for (index, id) in self.run_order.iter().enumerate() {
                    let Some(run) = self.runs.get(id) else {
                        continue;
                    };
                    let status = if self.state.active.as_ref() == Some(id) {
                        "Running"
                    } else if pending.contains(id) {
                        "Queued"
                    } else {
                        continue;
                    };
                    let label = run_label(
                        run.cell.as_deref(),
                        &run.actor,
                        &numbers,
                        self.attachment.id(),
                    );
                    lines.push(Line::raw(format!("#{} · {status} · {label}", index + 1)));
                }
                if lines.is_empty() {
                    lines.push(Line::raw("No active or queued runs"));
                }
                self.emit_command_lines(screen, lines)?;
            }
            "resume" | "resolve" => {
                self.drain_stream(screen)?;
                let pause = self
                    .state
                    .pause
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("The queue is running"))?;
                if name == "resolve" && self.reviewed_pause.as_ref() != Some(&pause) {
                    self.review_pause(screen)?;
                    bail!("Review the two versions before choosing.");
                }
                let request = if name == "resume" {
                    Request::Resume { pause: pause.id }
                } else {
                    let choice = match argument {
                        "current" => Resolution::Current,
                        "cancel" => Resolution::Cancel,
                        _ => bail!("Use :resolve current or :resolve cancel"),
                    };
                    Request::Resolve {
                        pause: pause.id,
                        choice,
                        revision: pause.current_revision,
                    }
                };
                self.request(request)?;
                self.notice.clear();
            }
            "cancel" => {
                self.drain_stream(screen)?;
                ensure!(
                    !argument.is_empty(),
                    "Use :cancel #N. See :queue for run numbers."
                );
                self.request(Request::Cancel {
                    id: self.resolve_run(argument)?,
                })?;
            }
            "discard" => {
                self.discard_draft_with_screen(Some(screen))?;
            }
            "ours" | "theirs" => {
                self.resolve_conflict_with_screen(name == "theirs", Some(screen))?;
            }
            "keep" => {
                self.drain_stream(screen)?;
                if argument.is_empty() {
                    if let Some(old_target) = &self.target {
                        self.pending_sql_connections.remove(&old_target.id);
                    }
                    let source = self.editor.source();
                    let kind = self.active_kind();
                    self.activate(None, true, None);
                    self.draft_kind = kind;
                    self.editor.sync(&source, source.len(), true);
                    self.publish(false, screen)?;
                } else {
                    let before_seq = self.cursor.sequence;
                    self.request(Request::Keep {
                        id: self.resolve_run(argument)?,
                    })?;
                    self.sync_stream_until(screen, Duration::from_millis(250), |nb| {
                        nb.cursor.sequence > before_seq
                    })?;
                }
            }
            "help" => {
                self.emit_command_lines(
                    screen,
                    vec![
                        Line::raw(
                            "Ctrl+Enter / Ctrl+J  Run · Ctrl+C  Interrupt · Ctrl+D  Navigate · Ctrl+G  REPL/Overview · /  Palette",
                        ),
                        Line::raw(
                            "Cells: j/k Select · Enter Edit · a/b Below/Above · J/K Move · c Dup · m/y/s Md/Code/SQL · x Clear · dd Delete",
                        ),
                        Line::raw(
                            "Palette: /run /all /above /below /restart /clear /md /code /sql /connect /connections /schema /save-clean /overview /quit",
                        ),
                        Line::raw(
                            ":w [path]  Save · :w-clean  Save source-only · :w!  Overwrite · :wq  Save & quit · :q  Quit · :q!  Force quit",
                        ),
                        Line::raw(
                            ":connect <name>  Set SQL connection · :connections  List connections · :schema [table]  Inspect schema",
                        ),
                        Line::raw(":e path  Open · :new  New notebook · :recent  Recent notebooks"),
                        Line::raw(
                            ":queue  Waiting runs · :resume  Resume after failure · :history  All runs",
                        ),
                        Line::raw(":resolve current|cancel  Review a changed cell"),
                        Line::raw(
                            ":cancel #N  Cancel a waiting run · :keep #N  Keep a scratch result",
                        ),
                        Line::raw(":draft  Open recovered edits · :discard  Discard local edits"),
                        Line::raw(
                            ":ours  Keep my edits · :theirs  Use latest code · :keep  Copy edits to a new cell",
                        ),
                    ],
                )?;
            }
            _ => bail!("Unknown command :{name}. Use :help or /help."),
        }
        Ok(false)
    }

    fn recall_cell(&mut self, up: bool) -> bool {
        if self.draft().is_some() {
            return false;
        }
        let source = self.editor.source();
        let cursor = self.editor.cursor().min(source.len());
        let insert = self.editor.mode() == Mode::Insert;
        if up {
            if source[..cursor].contains('\n') || self.cells.is_empty() {
                return false;
            }
            let next_pos = match &self.target {
                None => self.cells.len() - 1,
                Some(target) => {
                    let Some(pos) = self.cells.iter().position(|c| c.id == target.id) else {
                        return false;
                    };
                    if pos == 0 {
                        return false;
                    }
                    pos - 1
                }
            };
            let cell = Target::from(&self.cells[next_pos]);
            self.activate(Some(cell), insert, None);
            self.editor.position(0, insert);
            return true;
        }
        if source[cursor..].contains('\n') {
            return false;
        }
        let Some(target) = &self.target else {
            return false;
        };
        let Some(pos) = self.cells.iter().position(|c| c.id == target.id) else {
            return false;
        };
        if pos + 1 < self.cells.len() {
            let cell = Target::from(&self.cells[pos + 1]);
            let end = cell.base.len();
            self.activate(Some(cell), insert, None);
            self.editor.position(end, insert);
        } else {
            self.activate(None, insert, None);
        }
        true
    }

    fn key(&mut self, key: KeyEvent, screen: &mut InlineScreen) -> Result<KeyResult> {
        if key.kind == KeyEventKind::Release {
            return Ok(KeyResult {
                exit: false,
                redraw: false,
            });
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if matches!(self.focus, Focus::Input) && self.editor.prompt().is_some() {
            self.editor.key(key)?;
            return Ok(KeyResult {
                exit: false,
                redraw: true,
            });
        }
        if ctrl
            && key.code == KeyCode::Char('c')
            && !matches!(self.focus, Focus::Command(..) | Focus::Palette { .. })
        {
            if let Some(id) = self.state.active.clone() {
                self.request(Request::Interrupt { id })?;
                self.clear_stdin_focus();
                self.notice = "Interrupt requested".into();
            } else if self.require_close().is_ok() {
                return Ok(KeyResult {
                    exit: true,
                    redraw: false,
                });
            } else {
                self.notice = "Use :w to save or :q! to close".into();
            }
            return Ok(KeyResult {
                exit: false,
                redraw: true,
            });
        }

        if self.view_mode == ViewMode::Overview
            && !self.overview_output.is_empty()
            && key.code == KeyCode::Esc
            && !matches!(
                self.focus,
                Focus::Command(..) | Focus::Palette { .. } | Focus::Stdin { .. }
            )
        {
            self.overview_output.clear();
            return Ok(KeyResult {
                exit: false,
                redraw: true,
            });
        }
        if ctrl
            && key.code == KeyCode::Char('g')
            && !matches!(
                self.focus,
                Focus::Command(..)
                    | Focus::Palette { .. }
                    | Focus::Stdin { .. }
                    | Focus::Recent { .. }
                    | Focus::Recovery
            )
        {
            self.toggle_view(screen)?;
            return Ok(KeyResult {
                exit: false,
                redraw: true,
            });
        }

        self.notice.clear();
        if self.view_mode == ViewMode::Overview
            && !matches!(self.focus, Focus::Command(..) | Focus::Palette { .. })
        {
            self.overview_output.clear();
        }
        let focus = std::mem::replace(&mut self.focus, Focus::Input);
        let exit = match focus {
            Focus::Input => {
                match (key.code, ctrl, self.editor.mode()) {
                    (KeyCode::Enter | KeyCode::Char('j'), true, _) => {
                        if let Some(cell_id) = self.publish(true, screen)? {
                            if self.view_mode == ViewMode::Overview {
                                self.navigate(Some(cell_id));
                            } else {
                                self.activate(None, true, None);
                            }
                        }
                    }
                    (KeyCode::Enter, false, Mode::Normal)
                        if self.active_kind() == CellKind::Markdown =>
                    {
                        if let Some(cell_id) = self.publish(true, screen)? {
                            if self.view_mode == ViewMode::Overview {
                                self.navigate(Some(cell_id));
                            } else {
                                self.activate(None, true, None);
                            }
                        }
                    }
                    (KeyCode::Char('p'), true, _) => {
                        self.focus = Focus::Input;
                        self.open_palette();
                    }
                    (KeyCode::Char('/'), false, Mode::Insert)
                        if self.editor.source().is_empty() =>
                    {
                        self.focus = Focus::Input;
                        self.open_palette();
                    }
                    (KeyCode::Char('d'), true, Mode::Normal) => {
                        let id = self.publish(false, screen)?;
                        self.navigate(id);
                    }
                    (KeyCode::Esc, false, Mode::Normal) if self.view_mode == ViewMode::Overview => {
                        let id = self.publish(false, screen)?;
                        self.navigate(id);
                    }
                    (KeyCode::Char(':'), false, Mode::Normal) => {
                        self.open_command();
                    }
                    (KeyCode::Up, false, Mode::Insert | Mode::Normal) => {
                        if !self.recall_cell(true) {
                            self.editor.key(key)?;
                        }
                    }
                    (KeyCode::Down, false, Mode::Insert | Mode::Normal) => {
                        if !self.recall_cell(false) {
                            self.editor.key(key)?;
                        }
                    }
                    _ => self.editor.key(key)?,
                }
                false
            }
            Focus::Cells { id, deleting } => {
                self.focus = Focus::Cells {
                    id: id.clone(),
                    deleting: false,
                };
                let at = id
                    .as_ref()
                    .and_then(|id| self.cells.iter().position(|c| c.id == *id));
                match (key.code, ctrl) {
                    (KeyCode::Char(':'), false) => self.open_command(),
                    (KeyCode::Char('/'), false) | (KeyCode::Char('p'), true) => {
                        self.open_palette();
                    }
                    (KeyCode::Enter | KeyCode::Char('j'), true) => {
                        self.publish(true, screen)?;
                    }
                    (KeyCode::Enter, false) => {
                        self.activate(self.target.clone(), id.is_none(), None);
                    }
                    (KeyCode::Char('a' | 'b'), false) => {
                        let after = usize::from(key.code == KeyCode::Char('a'));
                        self.activate(None, true, Some(at.map_or(0, |index| index + after)));
                    }
                    (KeyCode::Up | KeyCode::Down | KeyCode::Char('j' | 'k' | 'g' | 'G'), false) => {
                        let last = self.cells.len().saturating_sub(1);
                        let next = match key.code {
                            KeyCode::Up | KeyCode::Char('k') => {
                                at.unwrap_or(last).saturating_sub(1)
                            }
                            KeyCode::Char('g') => 0,
                            KeyCode::Char('G') => last,
                            _ => at.map_or(0, |index| (index + 1).min(last)),
                        };
                        self.navigate(self.cells.get(next).map(|cell| cell.id.clone()));
                    }
                    (KeyCode::Char('J'), false) => {
                        self.move_current_cell(MoveTarget::Down, screen)?;
                    }
                    (KeyCode::Char('K'), false) => {
                        self.move_current_cell(MoveTarget::Up, screen)?;
                    }
                    (KeyCode::Char('c'), false) => {
                        self.duplicate_current_cell(screen)?;
                    }
                    (KeyCode::Char('m'), false) => {
                        self.set_cell_kind(CellKind::Markdown, screen)?;
                    }
                    (KeyCode::Char('y'), false) => {
                        self.set_cell_kind(CellKind::Code, screen)?;
                    }
                    (KeyCode::Char('s'), false) => {
                        self.set_cell_kind(CellKind::Sql, screen)?;
                    }
                    (KeyCode::Char('x'), false) => {
                        if let Some(cell) = self.current_cell_for_op() {
                            self.clear_outputs(Some(cell.id), screen)?;
                        }
                    }
                    (KeyCode::Char('d'), false) if deleting => {
                        self.delete_current_cell(screen)?;
                    }
                    (KeyCode::Char('d'), false) => {
                        self.focus = Focus::Cells { id, deleting: true };
                    }
                    (KeyCode::Char('i'), false) => self.activate(None, true, None),
                    (KeyCode::Esc, false) if self.view_mode == ViewMode::Repl => {
                        self.activate(None, true, None);
                    }
                    _ => {}
                }
                false
            }
            Focus::Command(mut command, previous) => {
                match key.code {
                    KeyCode::Esc | KeyCode::Char('c') if key.code == KeyCode::Esc || ctrl => {
                        self.focus = *previous;
                        return Ok(KeyResult {
                            exit: false,
                            redraw: true,
                        });
                    }
                    KeyCode::Enter => {
                        self.focus = *previous;
                        return self
                            .command(command, screen)
                            .map(|exit| KeyResult { exit, redraw: true });
                    }
                    KeyCode::Backspace => {
                        command.pop();
                    }
                    KeyCode::Char(character) if !ctrl => command.push(character),
                    _ => {}
                }
                self.focus = Focus::Command(command, previous);
                false
            }
            Focus::Palette {
                mut query,
                mut selected,
                previous,
            } => {
                match key.code {
                    KeyCode::Esc => {
                        self.focus = *previous;
                        return Ok(KeyResult {
                            exit: false,
                            redraw: true,
                        });
                    }
                    KeyCode::Char('c') if ctrl => {
                        self.focus = *previous;
                        return Ok(KeyResult {
                            exit: false,
                            redraw: true,
                        });
                    }
                    KeyCode::Backspace => {
                        if query.is_empty() {
                            self.focus = *previous;
                            return Ok(KeyResult {
                                exit: false,
                                redraw: true,
                            });
                        }
                        query.pop();
                        selected = 0;
                    }
                    KeyCode::Up => {
                        selected = selected.saturating_sub(1);
                    }
                    KeyCode::Char('k' | 'p') if ctrl => {
                        selected = selected.saturating_sub(1);
                    }
                    KeyCode::Down => {
                        let count = palette::filter_commands(&query).len();
                        if count > 0 {
                            selected = (selected + 1).min(count - 1);
                        }
                    }
                    KeyCode::Char('j' | 'n') if ctrl => {
                        let count = palette::filter_commands(&query).len();
                        if count > 0 {
                            selected = (selected + 1).min(count - 1);
                        }
                    }
                    KeyCode::Enter | KeyCode::Tab => {
                        let matches = palette::filter_commands(&query);
                        self.focus = *previous;
                        if matches.is_empty() {
                            self.notice = format!("Unknown command /{query}. Use /help.");
                            return Ok(KeyResult {
                                exit: false,
                                redraw: true,
                            });
                        }
                        let entry = matches[selected.min(matches.len() - 1)];
                        let (_, arg) = palette::split_query(&query);
                        return self
                            .run_palette_command(entry.command, arg, &query, screen)
                            .map(|exit| KeyResult { exit, redraw: true });
                    }
                    KeyCode::Char(character) if !ctrl => {
                        query.push(character);
                        selected = 0;
                    }
                    _ => {}
                }
                self.focus = Focus::Palette {
                    query,
                    selected,
                    previous,
                };
                false
            }
            Focus::Stdin {
                run,
                sequence,
                prompt,
                password,
                input,
                previous,
            } => {
                return self
                    .handle_stdin_key(key, run, sequence, prompt, password, input, previous);
            }
            Focus::Recent { paths, mut index } => {
                match key.code {
                    KeyCode::Esc => {
                        return Ok(KeyResult {
                            exit: false,
                            redraw: true,
                        });
                    }
                    KeyCode::Up | KeyCode::Char('k') => index = index.saturating_sub(1),
                    KeyCode::Down | KeyCode::Char('j') => index = (index + 1).min(paths.len() - 1),
                    KeyCode::Enter => {
                        self.drain_stream(screen)?;
                        self.require_close()?;
                        let mut notebook = Self::open(Some(&paths[index]), None)?;
                        notebook.has_scrollback = self.has_scrollback;
                        notebook.view_mode = self.view_mode;
                        notebook.default_sql_connection = self.default_sql_connection.clone();
                        if notebook.view_mode == ViewMode::Overview {
                            notebook.refresh_missing_cell_previews();
                            notebook.navigate(notebook.cells.last().map(|c| c.id.clone()));
                        } else {
                            notebook.show_existing(screen)?;
                        }
                        std::mem::swap(self, &mut notebook);
                        return Ok(KeyResult {
                            exit: false,
                            redraw: true,
                        });
                    }
                    _ => {}
                }
                self.focus = Focus::Recent { paths, index };
                false
            }
            Focus::Recovery => {
                let restore = match key.code {
                    KeyCode::Char('y') => true,
                    KeyCode::Char('n') => false,
                    KeyCode::Esc => {
                        return Ok(KeyResult {
                            exit: true,
                            redraw: false,
                        });
                    }
                    _ => {
                        self.focus = Focus::Recovery;
                        return Ok(KeyResult {
                            exit: false,
                            redraw: false,
                        });
                    }
                };
                let before_seq = self.cursor.sequence;
                self.request(Request::Recover { restore })?;
                self.sync_stream_until(screen, Duration::from_millis(400), |nb| {
                    nb.cursor.sequence > before_seq && !nb.state.recovery_available
                })?;
                if restore && !self.state.recovered_drafts.is_empty() {
                    self.activate_recovered()?;
                } else if restore {
                    self.notice = "Recovered notebook".into();
                }
                self.show_existing(screen)?;
                if restore && !self.state.unknown_runs.is_empty() {
                    self.emit_lines(
                        screen,
                        vec![Line::styled(
                            "A previous run has an unknown outcome. Use :history for details.",
                            style_warning(),
                        )],
                    )?;
                }
                false
            }
        };
        Ok(KeyResult { exit, redraw: true })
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

fn format_stdin_prompt(prompt: &str, input: &str, password: bool) -> (String, String) {
    let label = if prompt.is_empty() {
        if password {
            "Password: ".to_owned()
        } else {
            "Input: ".to_owned()
        }
    } else {
        let cleaned = visible_text(prompt).replace('\n', " ");
        if cleaned.ends_with(char::is_whitespace) {
            cleaned
        } else {
            format!("{cleaned} ")
        }
    };
    let displayed = if password {
        "•".repeat(input.chars().count())
    } else {
        visible_text(input)
    };
    (label, displayed)
}

fn source_choice(first: &str, original: &str, second: &str, updated: &str) -> Vec<Line<'static>> {
    let mut lines = vec![Line::styled(first.to_owned(), style_emphasis())];
    lines.extend(text_lines(original, style_muted()));
    lines.push(Line::styled(second.to_owned(), style_emphasis()));
    lines.extend(highlight::highlight_python_lines(updated, color_enabled()));
    lines
}

fn cell_numbers(cells: &[CellState]) -> HashMap<&str, usize> {
    cells
        .iter()
        .enumerate()
        .map(|(index, cell)| (cell.id.as_str(), index + 1))
        .collect()
}

fn run_label(
    cell: Option<&str>,
    actor: &Actor,
    numbers: &HashMap<&str, usize>,
    own_id: &str,
) -> String {
    let target = cell.map_or_else(
        || "Scratch".into(),
        |id| {
            numbers
                .get(id)
                .map_or_else(|| "Deleted cell".into(), |index| format!("Cell {index}"))
        },
    );
    format!("{target} · {}", visible_text(actor_label(actor, own_id)))
}

fn actor_label<'a>(actor: &'a Actor, own_id: &str) -> &'a str {
    if actor.id == own_id {
        return "You";
    }
    match actor.kind {
        ActorKind::Mac => "Mac app",
        ActorKind::Terminal => "Terminal",
        ActorKind::Editor => "Another editor",
        ActorKind::Cli => match actor.id.as_str() {
            "vscode" => "VS Code",
            "zed" => "Zed",
            "cli" => "CLI",
            id if id.starts_with("agent:") => "Agent",
            id if uuid::Uuid::try_parse(id).is_ok() => "CLI",
            name => name,
        },
    }
}

fn pause_label(reason: PauseReason) -> &'static str {
    match reason {
        PauseReason::RunFailed => "Run failed",
        PauseReason::SourceChanged => "Cell changed",
        PauseReason::WorkerLost => "Python process ended",
    }
}

fn python_label(path: &Path) -> String {
    if path.as_os_str().is_empty() {
        return "no python".into();
    }
    if let Some(parent) = path.parent()
        && parent.file_name().is_some_and(|name| name == "bin")
        && let Some(env_name) = parent.parent().and_then(Path::file_name)
    {
        let text = env_name.to_string_lossy();
        if text.contains("venv")
            || text.starts_with('.')
            || parent
                .parent()
                .is_some_and(|dir| dir.join("pyvenv.cfg").is_file())
        {
            return format!("py · {text}");
        }
    }
    path.file_name().map_or_else(
        || "python".into(),
        |name| name.to_string_lossy().into_owned(),
    )
}

pub(crate) fn visible_text(text: &str) -> String {
    use std::fmt::Write;
    let mut output = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\r' => {}
            '\t' => output.push_str("    "),
            '\n' => output.push(character),
            character if character.is_control() => {
                let _ = write!(output, "\\u{{{:x}}}", character as u32);
            }
            character => output.push(character),
        }
    }
    output
}

fn text_lines(text: &str, style: Style) -> Vec<Line<'static>> {
    visible_text(text)
        .split_terminator('\n')
        .map(|line| Line::styled(line.to_owned(), style))
        .collect()
}

fn stream_style(name: Option<&str>) -> Style {
    if name == Some("stderr") {
        style_error()
    } else {
        Style::default()
    }
}

fn stream_lines(name: Option<&str>, text: &str, colored: bool) -> Vec<Line<'static>> {
    let base = stream_style(name);
    let mut style = base;
    output::styled_lines_colored(text, base, &mut style, colored)
}

fn output_lines(output: &Output, out_label: Option<&str>, colored: bool) -> Vec<Line<'static>> {
    if output.kind == "error" || !output.traceback.is_empty() {
        return output::traceback_lines(
            &output.traceback,
            output.ename.as_deref(),
            output.evalue.as_deref(),
            colored,
        );
    }
    let mut lines = Vec::new();
    let text = output
        .text
        .as_deref()
        .or_else(|| output.data.get("text/plain").map(String::as_str));
    if output.kind == "execute_result"
        && let Some(label) = out_label
        && (text.is_some() || output.data.contains_key("image/png"))
    {
        lines.push(Line::styled(label.to_owned(), style_out_label()));
    }
    if let Some(text) = text {
        lines.extend(stream_lines(
            output.name.as_deref().or(Some(&output.kind)),
            text,
            colored,
        ));
    }
    if output.data.contains_key("image/png") {
        lines.push(Line::styled(
            "PNG image · inspect in the Mac app or export from the CLI",
            style_muted(),
        ));
    }
    lines
}

fn rail_style(notebook: &Notebook) -> Style {
    if !color_enabled() {
        return Style::new().add_modifier(Modifier::DIM);
    }
    if notebook.conflict.is_some() || notebook.state.pause.is_some() {
        return Style::new().fg(Color::Yellow);
    }
    if matches!(notebook.focus, Focus::Palette { .. } | Focus::Stdin { .. }) {
        return Style::new().fg(Color::Cyan);
    }
    if notebook.active_kind() == CellKind::Markdown {
        return Style::new().fg(Color::Green);
    }
    match (&notebook.focus, notebook.editor.mode()) {
        (Focus::Cells { .. }, _) => Style::new().fg(Color::Blue),
        (_, Mode::Visual) => Style::new().fg(Color::Magenta),
        (_, Mode::Insert) => Style::new().fg(Color::Cyan),
        _ => Style::new().fg(Color::Blue),
    }
}

fn editor_lines(
    editor: &Editor,
    kind: CellKind,
    width: u16,
    colored: bool,
) -> (Vec<Line<'static>>, usize, usize) {
    let source = editor.source();
    let selection = editor.selection();
    let highlights = match kind {
        CellKind::Code | CellKind::Sql => highlight::highlight_python_spans(&source, colored),
        CellKind::Markdown => highlight::highlight_markdown_spans(&source, colored),
    };
    let width = usize::from(width.max(1));
    let mut lines = Vec::new();
    let mut spans = Vec::<Span<'static>>::new();
    let (mut column, mut row) = (0, 0);
    let mut cursor = (0, 0);
    let mut span_idx = 0usize;

    for (offset, character) in source
        .char_indices()
        .chain(std::iter::once((source.len(), '\n')))
    {
        while span_idx < highlights.len() && highlights[span_idx].0.end <= offset {
            span_idx += 1;
        }
        let base_style = highlights
            .get(span_idx)
            .filter(|(range, _)| range.contains(&offset))
            .map_or(Style::default(), |(_, style)| *style);

        let display = visible_text(&character.to_string());
        let cells = display.width();
        if character != '\n' && column > 0 && column + cells > width {
            lines.push(Line::from(std::mem::take(&mut spans)));
            column = 0;
            row += 1;
        }
        if editor.cursor() == offset {
            cursor = (column.min(width - 1), row);
        }
        if character == '\n' {
            lines.push(Line::from(std::mem::take(&mut spans)));
            column = 0;
            row += 1;
        } else {
            let selected = selection
                .as_ref()
                .is_some_and(|range| range.contains(&offset));
            let style = if selected {
                base_style.add_modifier(Modifier::REVERSED)
            } else {
                base_style
            };
            if let Some(last) = spans.last_mut().filter(|last| last.style == style) {
                last.content.to_mut().push_str(&display);
            } else {
                spans.push(Span::styled(display, style));
            }
            column += cells;
        }
    }
    (lines, cursor.0, cursor.1)
}

fn desired_viewport_height(notebook: &Notebook, term_w: u16, term_h: u16) -> u16 {
    let max_body = (usize::from(term_h) / 2)
        .clamp(3, 12)
        .min(usize::from(term_h).saturating_sub(2).max(1));
    let content_w = term_w.saturating_sub(2).max(1);
    let body_rows = match &notebook.focus {
        Focus::Palette { query, .. } => {
            let matches = palette::filter_commands(query).len();
            let list_rows = matches.clamp(1, palette::MAX_VISIBLE_ROWS);
            (1 + list_rows).min(usize::from(term_h).saturating_sub(2).max(1))
        }
        Focus::Recent { paths, .. } => paths.len().clamp(1, 6.min(max_body)),
        Focus::Recovery | Focus::Stdin { .. } => 1,
        Focus::Cells { id, .. } => {
            let (lines, _, _) =
                editor_lines(&notebook.editor, notebook.active_kind(), content_w, false);
            let has_preview = id
                .as_ref()
                .is_some_and(|cid| notebook.cell_previews.contains_key(cid));
            let rows = lines.len().clamp(1, max_body.min(6)) + usize::from(has_preview);
            rows.clamp(1, max_body)
        }
        Focus::Input | Focus::Command(..) => {
            let (lines, _, _) =
                editor_lines(&notebook.editor, notebook.active_kind(), content_w, false);
            lines.len().clamp(1, max_body)
        }
    };
    let total = 1 + body_rows + 1;
    (total as u16).clamp(1, term_h.max(1))
}

struct OverviewLayout {
    lines: Vec<Line<'static>>,
    focus_range: (usize, usize),
    cursor: Option<(usize, usize)>,
}

struct OverviewParams<'a> {
    cells: &'a [CellState],
    cell_previews: &'a HashMap<String, (bool, String)>,
    selected_id: Option<&'a str>,
    editing_target_id: Option<&'a str>,
    editing_new_at: Option<usize>,
    editor: &'a Editor,
    active_kind: CellKind,
    default_sql_connection: &'a str,
    width: u16,
    colored: bool,
}

fn build_overview_lines(params: &OverviewParams<'_>) -> OverviewLayout {
    let OverviewParams {
        cells,
        cell_previews,
        selected_id,
        editing_target_id,
        editing_new_at,
        editor,
        active_kind,
        default_sql_connection,
        width,
        colored,
    } = *params;
    let content_w = width.saturating_sub(4).max(1);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut focus_range = (0usize, 1usize);
    let mut cursor: Option<(usize, usize)> = None;

    let render_new_editor = |lines: &mut Vec<Line<'static>>,
                             focus_range: &mut (usize, usize),
                             cursor: &mut Option<(usize, usize)>| {
        let start = lines.len();
        let kind_label = match active_kind {
            CellKind::Code => "New Code cell".to_owned(),
            CellKind::Markdown => "New Markdown cell".to_owned(),
            CellKind::Sql => format!("New SQL cell (@{})", visible_text(default_sql_connection)),
        };
        lines.push(Line::from(vec![
            Span::styled("› ", style_action().add_modifier(Modifier::BOLD)),
            Span::styled(kind_label, style_code_header()),
        ]));
        let (raw_lines, cx, cy) = editor_lines(editor, active_kind, content_w, colored);
        let editor_start = lines.len();
        let rail = if colored {
            Style::new().fg(Color::Cyan)
        } else {
            Style::new().add_modifier(Modifier::BOLD)
        };
        if editor.source().is_empty() && editor.mode() == Mode::Insert && editor.prompt().is_none()
        {
            let placeholder = match active_kind {
                CellKind::Code => "Write Python… (/ for commands)",
                CellKind::Markdown => "Write Markdown… (Ctrl+Enter to render)",
                CellKind::Sql => "Write SQL… (/ for commands)",
            };
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled("┃ ", rail),
                Span::styled(placeholder, style_muted()),
            ]));
        } else {
            for line in raw_lines {
                let mut spans = Vec::with_capacity(line.spans.len() + 2);
                spans.push(Span::raw("  "));
                spans.push(Span::styled("┃ ", rail));
                spans.extend(line.spans);
                lines.push(Line::from(spans));
            }
        }
        *cursor = Some((4 + cx, editor_start + cy));
        lines.push(Line::raw(""));
        *focus_range = (start, lines.len());
    };

    if cells.is_empty() && editing_new_at.is_none() {
        lines.push(Line::styled(
            "  No cells yet — press i to write a cell, or Ctrl+G for REPL",
            style_muted(),
        ));
        return OverviewLayout {
            lines,
            focus_range: (0, 1),
            cursor: None,
        };
    }

    let mut inserted_new = false;
    for (idx, cell) in cells.iter().enumerate() {
        if let Some(pos) = editing_new_at
            && pos == idx
            && !inserted_new
        {
            render_new_editor(&mut lines, &mut focus_range, &mut cursor);
            inserted_new = true;
        }

        let start = lines.len();
        let is_editing = editing_target_id == Some(cell.id.as_str());
        let is_selected = is_editing || selected_id == Some(cell.id.as_str());
        let marker = if is_selected { "› " } else { "  " };
        let marker_style = if is_selected {
            style_action().add_modifier(Modifier::BOLD)
        } else {
            style_muted()
        };
        let (badge, badge_style) = match cell.kind {
            CellKind::Code => (format!("In [{}]", idx + 1), style_code_header()),
            CellKind::Markdown => (format!("Md [{}]", idx + 1), style_markdown_header()),
            CellKind::Sql => {
                let conn = visible_text(
                    cell.sql_connection
                        .as_deref()
                        .filter(|c| !c.is_empty())
                        .unwrap_or("local"),
                );
                let into_part = cell
                    .sql_into
                    .as_deref()
                    .filter(|v| !v.is_empty())
                    .map(|v| format!(" → {}", visible_text(v)))
                    .unwrap_or_default();
                (
                    format!("SQL [{}] @{conn}{into_part}", idx + 1),
                    style_code_header(),
                )
            }
        };
        let mut header = vec![
            Span::styled(marker, marker_style),
            Span::styled(badge, badge_style),
        ];
        if cell.previous_session {
            header.push(Span::styled(" · saved", style_muted()));
        }
        if let Some(ms) = cell.exec_ms {
            header.push(Span::styled(
                format!(" · {}", output::format_duration(ms)),
                style_muted(),
            ));
        }
        if cell
            .result_revision
            .is_some_and(|result_rev| result_rev != cell.revision)
        {
            header.push(Span::styled(" · stale", style_warning()));
        }
        lines.push(Line::from(header));

        let rail_glyph = if is_selected { "┃ " } else { "│ " };
        let rail_style = if is_selected {
            if colored {
                Style::new().fg(Color::Cyan)
            } else {
                style_emphasis()
            }
        } else {
            style_muted()
        };

        if is_editing {
            let (raw_lines, cx, cy) = editor_lines(editor, cell.kind, content_w, colored);
            let editor_start = lines.len();
            for line in raw_lines {
                let mut spans = Vec::with_capacity(line.spans.len() + 2);
                spans.push(Span::raw("  "));
                spans.push(Span::styled(rail_glyph, rail_style));
                spans.extend(line.spans);
                lines.push(Line::from(spans));
            }
            cursor = Some((4 + cx, editor_start + cy));
        } else {
            let source_lines = match cell.kind {
                CellKind::Markdown => highlight::render_markdown_lines(&cell.source, colored),
                CellKind::Code | CellKind::Sql => {
                    highlight::highlight_python_lines(&cell.source, colored)
                }
            };
            let max_lines = if is_selected { 12 } else { 5 };
            let total = source_lines.len();
            for line in source_lines.into_iter().take(max_lines) {
                let mut spans = Vec::with_capacity(line.spans.len() + 2);
                spans.push(Span::raw("  "));
                spans.push(Span::styled(rail_glyph, rail_style));
                spans.extend(line.spans);
                lines.push(Line::from(spans));
            }
            if total > max_lines {
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(rail_glyph, rail_style),
                    Span::styled(format!("… (+{} lines)", total - max_lines), style_muted()),
                ]));
            }
        }

        if let Some((is_err, preview)) = cell_previews.get(&cell.id) {
            let preview_style = if *is_err {
                style_error()
            } else {
                style_muted()
            };
            lines.push(Line::from(vec![
                Span::styled("    ↳ ", style_muted()),
                Span::styled(preview.clone(), preview_style),
            ]));
        } else if cell.outputs.count > 0 {
            lines.push(Line::styled(
                format!(
                    "    ↳ {} output{}",
                    cell.outputs.count,
                    if cell.outputs.count == 1 { "" } else { "s" }
                ),
                style_muted(),
            ));
        }

        lines.push(Line::raw(""));
        if is_selected {
            focus_range = (start, lines.len());
        }
    }

    if editing_new_at.is_some() && !inserted_new {
        render_new_editor(&mut lines, &mut focus_range, &mut cursor);
    }

    OverviewLayout {
        lines,
        focus_range,
        cursor,
    }
}

fn adjust_overview_scroll(
    current_scroll: usize,
    focus_range: (usize, usize),
    cursor_y: Option<usize>,
    viewport_height: usize,
    total_lines: usize,
) -> usize {
    if viewport_height == 0 || total_lines <= viewport_height {
        return 0;
    }
    let max_scroll = total_lines.saturating_sub(viewport_height);
    let mut scroll = current_scroll.min(max_scroll);
    if let Some(cy) = cursor_y {
        if cy < scroll {
            scroll = cy;
        } else if cy >= scroll + viewport_height {
            scroll = cy + 1 - viewport_height;
        }
    } else {
        let (start, end) = focus_range;
        if start < scroll {
            scroll = start;
        } else if end > scroll + viewport_height {
            scroll = end.saturating_sub(viewport_height).min(start);
        }
    }
    scroll.min(max_scroll)
}

fn draw(screen: &mut InlineScreen, notebook: &mut Notebook) -> Result<Rect> {
    let (term_w, term_h) = screen.size();
    let desired = desired_viewport_height(notebook, term_w, term_h);
    screen.ensure_height(desired)?;
    let colored = color_enabled();
    let progress_line = notebook.active_progress_line();

    let frame = screen.terminal.draw(|frame| {
        let area = frame.area();
        if area.height == 0 || area.width == 0 {
            return;
        }
        // Top status strip
        let name = notebook
            .state
            .path
            .as_deref()
            .and_then(Path::file_name)
            .map_or_else(
                || "Untitled".into(),
                |name| name.to_string_lossy().into_owned(),
            );
        let mark = if notebook.dirty() || notebook.draft().is_some() {
            " *"
        } else {
            ""
        };
        let mut header_spans = vec![Span::styled(
            visible_text(&format!("{name}{mark}")),
            style_emphasis(),
        )];
        header_spans.push(Span::styled("  ·  ", style_muted()));
        if notebook.stream.disconnected {
            header_spans.push(Span::styled("● Disconnected", style_error()));
        } else if let Some(pause) = &notebook.state.pause {
            header_spans.push(Span::styled(
                format!("▲ Queue paused: {} · :queue", pause_label(pause.reason)),
                style_warning(),
            ));
        } else if let Some(prompt) = notebook
            .state
            .stdin_prompt
            .as_ref()
            .filter(|prompt| notebook.state.active.as_deref() == Some(prompt.run.as_str()))
        {
            let label = if prompt.password {
                "● Waiting for password"
            } else {
                "● Waiting for input"
            };
            header_spans.push(Span::styled(label, style_action()));
        } else if notebook.state.active.is_some() {
            let spinner = SPINNER_FRAMES[notebook.spinner_index % SPINNER_FRAMES.len()];
            let suffix = if notebook.state.pending.is_empty() {
                String::new()
            } else {
                format!(" · {} waiting", notebook.state.pending.len())
            };
            header_spans.push(Span::styled(
                format!("{spinner} Running{suffix}"),
                style_action(),
            ));
            if let Some(ref progress) = progress_line {
                header_spans.push(Span::styled(" · ", style_muted()));
                header_spans.push(Span::styled(visible_text(progress), style_muted()));
            }
        } else if !notebook.state.pending.is_empty() {
            header_spans.push(Span::styled(
                format!("● {} waiting", notebook.state.pending.len()),
                style_muted(),
            ));
        } else {
            if let Some(colab_label) = notebook.state.backend.display_label() {
                header_spans.push(Span::styled("● ", style_action()));
                header_spans.push(Span::styled(visible_text(&colab_label), style_action()));
            } else {
                let py = python_label(&notebook.state.python);
                let dot_style = if notebook.state.python.as_os_str().is_empty() {
                    style_warning()
                } else {
                    style_green()
                };
                header_spans.push(Span::styled("● ", dot_style));
                header_spans.push(Span::styled(visible_text(&py), style_muted()));
            }
            if let Some(ref drive) = notebook.state.drive {
                header_spans.push(Span::styled(" · ", style_muted()));
                let (label, style) = match drive.state {
                    turbobook::drive::DriveSyncState::Conflict => ("Drive !", style_error()),
                    turbobook::drive::DriveSyncState::Dirty => ("Drive •", style_warning()),
                    _ => ("Drive", style_muted()),
                };
                header_spans.push(Span::styled(label, style));
            }
        }
        if notebook.view_mode == ViewMode::Overview {
            header_spans.push(Span::styled("  ·  ", style_muted()));
            header_spans.push(Span::styled("Overview", style_action()));
            header_spans.push(Span::styled(" (Ctrl+G REPL)", style_muted()));
        }
        frame.render_widget(
            Line::from(header_spans),
            Rect::new(area.x, area.y, area.width, 1),
        );
        if area.height == 1 {
            return;
        }
        let body = Rect::new(
            area.x,
            area.y + 1,
            area.width,
            area.height.saturating_sub(2),
        );
        let footer = Rect::new(area.x, area.bottom() - 1, area.width, 1);

        if body.height > 0 {
            if notebook.view_mode == ViewMode::Overview
                && !matches!(
                    notebook.focus,
                    Focus::Palette { .. }
                        | Focus::Stdin { .. }
                        | Focus::Recent { .. }
                        | Focus::Recovery
                )
            {
                let drawer_h = if notebook.overview_output.is_empty() || body.height <= 4 {
                    0
                } else {
                    (notebook.overview_output.len() as u16 + 1).min(body.height / 2)
                };
                let cells_area = Rect::new(
                    body.x,
                    body.y,
                    body.width,
                    body.height.saturating_sub(drawer_h),
                );
                let editing_target_id = if matches!(notebook.focus, Focus::Input) {
                    notebook.target.as_ref().map(|t| t.id.as_str())
                } else {
                    None
                };
                let editing_new_at =
                    if matches!(notebook.focus, Focus::Input) && notebook.target.is_none() {
                        Some(notebook.insert_at.unwrap_or(notebook.cells.len()))
                    } else {
                        None
                    };
                let selected_id = match &notebook.focus {
                    Focus::Cells { id, .. } => id.as_deref(),
                    Focus::Command(_, prev) => match prev.as_ref() {
                        Focus::Cells { id, .. } => id.as_deref(),
                        _ => notebook.target.as_ref().map(|t| t.id.as_str()),
                    },
                    _ => notebook.target.as_ref().map(|t| t.id.as_str()),
                };
                let layout = build_overview_lines(&OverviewParams {
                    cells: &notebook.cells,
                    cell_previews: &notebook.cell_previews,
                    selected_id,
                    editing_target_id,
                    editing_new_at,
                    editor: &notebook.editor,
                    active_kind: notebook.active_kind(),
                    default_sql_connection: &notebook.default_sql_connection,
                    width: cells_area.width,
                    colored,
                });
                let scroll = adjust_overview_scroll(
                    notebook.overview_scroll,
                    layout.focus_range,
                    layout.cursor.map(|(_, y)| y),
                    usize::from(cells_area.height),
                    layout.lines.len(),
                );
                notebook.overview_scroll = scroll;
                frame.render_widget(
                    Paragraph::new(layout.lines).scroll((scroll as u16, 0)),
                    cells_area,
                );
                if matches!(notebook.focus, Focus::Input)
                    && notebook.editor.prompt().is_none()
                    && let Some((cx, cy)) = layout.cursor
                    && cy >= scroll
                    && cy - scroll < usize::from(cells_area.height)
                {
                    frame.set_cursor_position(Position::new(
                        (cells_area.x + cx as u16)
                            .min(cells_area.x + cells_area.width.saturating_sub(1)),
                        cells_area.y + (cy - scroll) as u16,
                    ));
                }
                if drawer_h > 0 {
                    let divider_y = cells_area.bottom();
                    let sep = "─".repeat(usize::from(body.width));
                    frame.render_widget(
                        Line::styled(sep, style_muted()),
                        Rect::new(body.x, divider_y, body.width, 1),
                    );
                    let drawer = Rect::new(body.x, divider_y + 1, body.width, drawer_h - 1);
                    frame.render_widget(Paragraph::new(notebook.overview_output.clone()), drawer);
                }
            } else {
                match &notebook.focus {
                    Focus::Palette {
                        query, selected, ..
                    } => {
                        let rail = rail_style(notebook);
                        let query_text = visible_text(query);
                        let prompt_line = Line::from(vec![
                            Span::styled("┃ ", rail),
                            Span::styled("/", style_action().add_modifier(Modifier::BOLD)),
                            Span::styled(query_text.clone(), Style::default()),
                        ]);
                        frame.render_widget(prompt_line, Rect::new(body.x, body.y, body.width, 1));
                        let cursor_x = (body.x
                            + 3
                            + query_text
                                .width()
                                .min(usize::from(body.width.saturating_sub(4)))
                                as u16)
                            .min(body.x + body.width.saturating_sub(1));
                        frame.set_cursor_position(Position::new(cursor_x, body.y));

                        let list_height = body.height.saturating_sub(1);
                        if list_height > 0 {
                            let matches = palette::filter_commands(query);
                            let rows = palette::render_rows(
                                &matches,
                                *selected,
                                usize::from(list_height),
                                body.width,
                                colored,
                            );
                            frame.render_widget(
                                Paragraph::new(rows),
                                Rect::new(body.x, body.y + 1, body.width, list_height),
                            );
                        }
                    }
                    Focus::Stdin {
                        prompt,
                        password,
                        input,
                        ..
                    } => {
                        let rail = rail_style(notebook);
                        let (label, displayed) = format_stdin_prompt(prompt, input, *password);
                        let prompt_line = Line::from(vec![
                            Span::styled("┃ ", rail),
                            Span::styled(
                                label.clone(),
                                style_action().add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(displayed.clone(), Style::default()),
                        ]);
                        frame.render_widget(prompt_line, Rect::new(body.x, body.y, body.width, 1));
                        let cursor_x = (body.x
                            + 2
                            + (label.width() + displayed.width())
                                .min(usize::from(body.width.saturating_sub(3)))
                                as u16)
                            .min(body.x + body.width.saturating_sub(1));
                        frame.set_cursor_position(Position::new(cursor_x, body.y));
                    }
                    Focus::Recent { paths, index } => {
                        let start =
                            index.saturating_sub(usize::from(body.height).saturating_sub(1));
                        let lines: Vec<Line<'static>> = paths
                            .iter()
                            .enumerate()
                            .skip(start)
                            .map(|(position, path)| {
                                let style = if position == *index {
                                    style_action()
                                } else {
                                    Style::default()
                                };
                                Line::styled(
                                    format!(
                                        "{} {}",
                                        if position == *index { "›" } else { " " },
                                        path.display()
                                    ),
                                    style,
                                )
                            })
                            .collect();
                        frame.render_widget(Paragraph::new(lines), body);
                    }
                    Focus::Recovery => frame.render_widget(
                        Paragraph::new("Restore the unsaved notebook from the previous session?"),
                        body,
                    ),
                    Focus::Cells { id, .. } => {
                        let preview = id
                            .as_ref()
                            .and_then(|cid| notebook.cell_previews.get(cid))
                            .cloned();
                        let code_height = if preview.is_some() && body.height > 1 {
                            body.height - 1
                        } else {
                            body.height
                        };
                        let content_w = body.width.saturating_sub(2).max(1);
                        let rail = rail_style(notebook);
                        if id.is_none() {
                            frame.render_widget(
                                Line::from(vec![
                                    Span::styled("┃ ", rail),
                                    Span::styled(
                                        "No cells yet — press i to write a cell",
                                        style_muted(),
                                    ),
                                ]),
                                Rect::new(body.x, body.y, body.width, 1),
                            );
                        } else {
                            let (raw_lines, _, _) = editor_lines(
                                &notebook.editor,
                                notebook.active_kind(),
                                content_w,
                                colored,
                            );
                            let railed = add_left_rail(raw_lines, rail);
                            frame.render_widget(
                                Paragraph::new(railed),
                                Rect::new(body.x, body.y, body.width, code_height),
                            );
                        }
                        if let Some((is_err, text)) = preview
                            && body.height > 1
                        {
                            let preview_style = if is_err { style_error() } else { style_muted() };
                            frame.render_widget(
                                Line::from(vec![
                                    Span::styled("  ↳ ", style_muted()),
                                    Span::styled(text, preview_style),
                                ]),
                                Rect::new(body.x, body.y + code_height, body.width, 1),
                            );
                        }
                    }
                    Focus::Input | Focus::Command(..) => {
                        let content_w = body.width.saturating_sub(2).max(1);
                        let rail = rail_style(notebook);
                        let (raw_lines, cursor_x, cursor_y) = editor_lines(
                            &notebook.editor,
                            notebook.active_kind(),
                            content_w,
                            colored,
                        );
                        notebook
                            .editor
                            .set_viewport(content_w as usize, body.height as usize);
                        let offset = cursor_y.saturating_sub(body.height as usize - 1);
                        let show_placeholder = matches!(notebook.focus, Focus::Input)
                            && notebook.editor.source().is_empty()
                            && notebook.editor.mode() == Mode::Insert
                            && notebook.editor.prompt().is_none();
                        let railed = if show_placeholder {
                            let placeholder = match notebook.active_kind() {
                                CellKind::Code => "Write Python… (/ for commands)",
                                CellKind::Markdown => "Write Markdown… (Ctrl+Enter to render)",
                                CellKind::Sql => "Write SQL… (/ for commands)",
                            };
                            vec![Line::from(vec![
                                Span::styled("┃ ", rail),
                                Span::styled(placeholder, style_muted()),
                            ])]
                        } else {
                            add_left_rail(raw_lines, rail)
                        };
                        frame
                            .render_widget(Paragraph::new(railed).scroll((offset as u16, 0)), body);
                        if matches!(notebook.focus, Focus::Input)
                            && notebook.editor.prompt().is_none()
                        {
                            let rail_offset = if body.width >= 2 { 2 } else { 0 };
                            frame.set_cursor_position(Position::new(
                                (body.x + rail_offset + cursor_x as u16)
                                    .min(body.x + body.width.saturating_sub(1)),
                                body.y + (cursor_y - offset) as u16,
                            ));
                        }
                    }
                }
            }
        }

        // Bottom footer strip
        let mut footer_cursor_x: Option<u16> = None;
        let footer_line: Line<'static> = match &notebook.focus {
            Focus::Command(text, _) => {
                let rendered = visible_text(&format!(":{text}"));
                footer_cursor_x = Some(
                    footer.x
                        + rendered
                            .width()
                            .min(usize::from(footer.width.saturating_sub(1)))
                            as u16,
                );
                Line::styled(rendered, style_action())
            }
            Focus::Palette { .. } => {
                Line::styled("↑/↓ Select · Tab/Enter Run · Esc Close", style_muted())
            }
            Focus::Stdin { password, .. } => {
                if !notebook.notice.is_empty() {
                    Line::styled(visible_text(&notebook.notice), style_warning())
                } else if *password {
                    Line::styled(
                        "Password hidden · Enter Submit · Ctrl+U Clear · Ctrl+C Interrupt",
                        style_muted(),
                    )
                } else {
                    Line::styled(
                        "Enter Submit · Ctrl+U Clear · Ctrl+C Interrupt",
                        style_muted(),
                    )
                }
            }
            Focus::Recovery => Line::styled("y Restore  n Discard  Esc Close", style_action()),
            Focus::Cells { id, deleting } => {
                let selected_cell = id.as_ref().and_then(|cid| {
                    notebook
                        .cells
                        .iter()
                        .enumerate()
                        .find(|(_, c)| c.id == *cid)
                });
                let mut spans = Vec::new();
                if let Some((position, cell)) = selected_cell {
                    spans.push(Span::styled(
                        format!("Cell {} of {}", position + 1, notebook.cells.len()),
                        style_emphasis(),
                    ));
                    spans.push(Span::styled(" · ", style_muted()));
                    let (kind_label, kind_style) = match cell.kind {
                        CellKind::Code => ("code", style_muted()),
                        CellKind::Markdown => ("md", style_green()),
                        CellKind::Sql => ("sql", style_emphasis()),
                    };
                    spans.push(Span::styled(kind_label, kind_style));
                } else {
                    spans.push(Span::styled("No cells", style_muted()));
                }
                if !notebook.notice.is_empty() {
                    spans.push(Span::styled("  ·  ", style_muted()));
                    spans.push(Span::styled(
                        visible_text(&notebook.notice),
                        style_warning(),
                    ));
                } else {
                    let keys = if *deleting {
                        "  ·  d Delete cell"
                    } else if footer.width >= 72 {
                        "  ·  j/k Enter a/b J/K Move c Dup m/y Md/Code / Cmd"
                    } else {
                        "  ·  Enter Edit · a/b · / Cmd"
                    };
                    spans.push(Span::styled(
                        keys,
                        if *deleting {
                            style_warning()
                        } else {
                            style_muted()
                        },
                    ));
                }
                Line::from(spans)
            }
            _ if !notebook.notice.is_empty() => {
                Line::styled(visible_text(&notebook.notice), style_warning())
            }
            Focus::Recent { .. } => {
                Line::styled("↑/↓ Select  Enter Open  Esc Close", style_muted())
            }
            Focus::Input => {
                if let Some((label, text)) = notebook.editor.prompt() {
                    let rendered = visible_text(&format!("{label}{text}"));
                    footer_cursor_x = Some(
                        footer.x
                            + rendered
                                .width()
                                .min(usize::from(footer.width.saturating_sub(1)))
                                as u16,
                    );
                    Line::styled(rendered, style_action())
                } else {
                    let (mode_label, mode_style) = match notebook.editor.mode() {
                        Mode::Insert => (
                            "Insert",
                            if colored {
                                Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
                            } else {
                                style_emphasis()
                            },
                        ),
                        Mode::Visual => (
                            "Visual",
                            if colored {
                                Style::new().fg(Color::Magenta).add_modifier(Modifier::BOLD)
                            } else {
                                style_emphasis()
                            },
                        ),
                        _ => (
                            "Normal",
                            if colored {
                                Style::new().fg(Color::Blue).add_modifier(Modifier::BOLD)
                            } else {
                                style_emphasis()
                            },
                        ),
                    };
                    let target = notebook
                        .target
                        .as_ref()
                        .and_then(|target| {
                            notebook.cells.iter().position(|cell| cell.id == target.id)
                        })
                        .map_or_else(
                            || "New cell".into(),
                            |position| format!("Cell {}", position + 1),
                        );
                    let run_hint = if notebook.active_kind() == CellKind::Markdown {
                        "Ctrl+Enter Render"
                    } else {
                        "Ctrl+Enter Run"
                    };
                    let mut spans = vec![Span::styled(mode_label, mode_style)];
                    match notebook.active_kind() {
                        CellKind::Markdown => {
                            spans.push(Span::styled(" · ", style_muted()));
                            spans.push(Span::styled("md", style_green()));
                        }
                        CellKind::Sql => {
                            let conn = notebook.displayed_sql_connection(
                                notebook.target.as_ref().map(|t| t.id.as_str()),
                            );
                            spans.push(Span::styled(" · ", style_muted()));
                            spans.push(Span::styled(
                                format!("sql @{}", visible_text(conn)),
                                style_action(),
                            ));
                        }
                        CellKind::Code => {}
                    }
                    let rest = match notebook.editor.mode() {
                        Mode::Normal => {
                            if footer.width < 52 {
                                format!(" · {target} · Ctrl+D Cells")
                            } else {
                                format!(" · {target} · {run_hint} · Ctrl+D Cells")
                            }
                        }
                        Mode::Visual => format!(" · {target} · Esc Normal"),
                        _ => {
                            if footer.width >= 66 {
                                format!(" · {target} · / Cmd · {run_hint} · Esc Normal")
                            } else {
                                format!(" · {target} · {run_hint} · Esc Normal")
                            }
                        }
                    };
                    spans.push(Span::styled(rest, style_muted()));
                    Line::from(spans)
                }
            }
        };
        if let Some(cx) = footer_cursor_x {
            frame.set_cursor_position(Position::new(cx, footer.y));
        }
        frame.render_widget(footer_line, footer);
    })?;
    Ok(frame.area)
}

fn add_left_rail(lines: Vec<Line<'static>>, rail: Style) -> Vec<Line<'static>> {
    lines
        .into_iter()
        .map(|line| {
            let mut spans = Vec::with_capacity(line.spans.len() + 1);
            spans.push(Span::styled("┃ ", rail));
            spans.extend(line.spans);
            Line::from(spans)
        })
        .collect()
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
    use super::*;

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
