use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::{IsTerminal, Stdout, stdout},
    net::Shutdown,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Result, bail, ensure};
use crossterm::{
    cursor::{MoveTo, Show},
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
        KeyModifiers, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
        PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode},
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
    client::{self, Attachment, Client},
    editor::{Editor, Mode, merge_sources},
    feedback::Action,
    protocol::{
        Actor, ActorKind, Cell, CellKind, Draft, Lifetime, Output, Pause, PauseReason, Reply,
        Request, Resolution, Run, RunEntry, Snapshot,
    },
};

mod output;

type Screen = Terminal<CrosstermBackend<Stdout>>;
const HEIGHT: u16 = 7;
const POLL: Duration = Duration::from_millis(100);
const EMPHASIS: Style = Style::new().add_modifier(Modifier::BOLD);
const MUTED: Style = Style::new().add_modifier(Modifier::DIM);
const ACTION: Style = Style::new().fg(Color::Cyan);
const WARNING: Style = Style::new().fg(Color::Yellow);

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
        let _ = execute!(
            stdout(),
            PopKeyboardEnhancementFlags,
            DisableBracketedPaste,
            Show
        );
        let _ = disable_raw_mode();
    }
}

#[derive(Clone)]
struct Target {
    id: String,
    revision: u64,
    base: String,
}

impl From<&Cell> for Target {
    fn from(cell: &Cell) -> Self {
        Self {
            id: cell.id.clone(),
            revision: cell.revision,
            base: cell.source.clone(),
        }
    }
}

enum Focus {
    Input,
    Cells { id: Option<String>, deleting: bool },
    Command(String, Box<Focus>),
    Recent { paths: Vec<PathBuf>, index: usize },
    Recovery,
}

/// Coalesce subscription notifications while a person types. The event cursor
/// still controls which output records enter terminal scrollback.
struct Updates {
    socket: UnixStream,
    signal: Receiver<()>,
    closed: bool,
}

impl Updates {
    fn open(client: &Client) -> Result<Self> {
        let mut frames = client.subscribe(None)?;
        let socket = frames.shutdown_handle()?;
        let (sender, signal) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("terminal-updates".into())
            .spawn(move || {
                while let Ok(Some(_)) = frames.recv() {
                    if let Err(mpsc::TrySendError::Disconnected(_)) = sender.try_send(()) {
                        break;
                    }
                }
            })?;
        Ok(Self {
            socket,
            signal,
            closed: false,
        })
    }

    fn changed(&mut self) -> Result<bool> {
        if self.closed {
            return Ok(false);
        }
        match self.signal.try_recv() {
            Ok(()) => Ok(true),
            Err(TryRecvError::Empty) => Ok(false),
            Err(TryRecvError::Disconnected) => {
                self.closed = true;
                bail!("The notebook connection closed. Reopen the notebook to reconnect.");
            }
        }
    }
}

impl Drop for Updates {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

struct Notebook {
    client: Client,
    attachment: Attachment,
    updates: Updates,
    state: Snapshot,
    editor: Editor,
    target: Option<Target>,
    insert_at: Option<usize>,
    focus: Focus,
    notice: String,
    last_draft: Option<Draft>,
    conflict: Option<Target>,
    reviewed_pause: Option<Pause>,
    latest_event: u64,
    started: HashSet<String>,
    streams: BTreeMap<String, (Option<String>, String, Style)>,
    last_activity: Instant,
}

struct KeyResult {
    exit: bool,
    redraw: bool,
}

impl Notebook {
    fn open(path: Option<&Path>, python: Option<&Path>) -> Result<Self> {
        let client = Client::open(path, Lifetime::Editor, python)?;
        let attachment = client.attach_as(ActorKind::Terminal)?;
        let updates = Updates::open(&client)?;
        let state = snapshot(&client)?;
        let focus = if state.recovery_available {
            Focus::Recovery
        } else {
            Focus::Input
        };
        Ok(Self {
            client,
            attachment,
            updates,
            latest_event: state.event,
            state,
            focus,
            editor: Editor::new("", true),
            target: None,
            insert_at: None,
            notice: String::new(),
            last_draft: None,
            conflict: None,
            reviewed_pause: None,
            started: HashSet::new(),
            streams: BTreeMap::new(),
            last_activity: Instant::now(),
        })
    }

    fn request(&self, request: Request) -> Result<Reply> {
        let action = Action::for_request(&request);
        self.client
            .call_as(request, self.attachment.id())
            .and_then(Reply::checked)
            .map_err(|error| anyhow::anyhow!(action.message(&error)))
    }

    fn show_existing(&self, screen: &mut Screen) -> Result<()> {
        let mut lines = Vec::new();
        for (index, cell) in self.state.cells.iter().enumerate() {
            let suffix = if cell.previous_session {
                " · saved result"
            } else {
                ""
            };
            lines.push(Line::styled(
                format!("In [{}]{suffix}", index + 1),
                EMPHASIS,
            ));
            lines.extend(text_lines(&cell.source, Style::default()));
            for output in &cell.outputs {
                lines.extend(output_lines(output));
            }
        }
        insert_before(screen, lines)
    }

    fn refresh(&mut self, screen: &mut Screen) -> Result<bool> {
        if !self.updates.changed()? && self.latest_event >= self.state.event {
            return Ok(false);
        }
        let Reply::Events(events) = self.request(Request::Events {
            after: self.latest_event,
        })?
        else {
            bail!("Could not read notebook activity.");
        };
        if events.is_empty() {
            return Ok(false);
        }
        self.state = snapshot(&self.client)?;
        let mut lines = Vec::new();
        for event in events {
            self.latest_event = self.latest_event.max(event.sequence);
            if event.kind == "resync" {
                lines.push(Line::styled(
                    "Some output was missed. Use :history to read the recorded results.",
                    WARNING,
                ));
                self.started.clear();
                self.streams.clear();
            }
            let Some(id) = event.run else { continue };
            if event.kind == "run_started" {
                self.run_header(&id, &mut lines)?;
            }
            if let Some(output) = event.output {
                self.run_header(&id, &mut lines)?;
                self.stream(&id, &output, &mut lines);
            }
            if event.kind == "run_finished" {
                self.flush_stream(&id, &mut lines);
                self.started.remove(&id);
            }
        }
        if self.state.active.is_none() {
            let streams = std::mem::take(&mut self.streams);
            for (_, (name, text, mut style)) in streams {
                lines.extend(output::styled_lines(
                    &text,
                    stream_style(name.as_deref()),
                    &mut style,
                ));
            }
        }
        analyze_focus(self);
        insert_before(screen, lines)?;
        self.review_pause(screen)?;
        Ok(true)
    }

    fn review_pause(&mut self, screen: &mut Screen) -> Result<()> {
        let pause = self
            .state
            .pause
            .as_ref()
            .filter(|pause| pause.reason == PauseReason::SourceChanged);
        if pause == self.reviewed_pause.as_ref() {
            return Ok(());
        }
        if let Some(pause) = pause {
            let Reply::Run(run) = self.request(Request::GetRun {
                id: pause.run.clone(),
            })?
            else {
                bail!("Could not read the queued code.");
            };
            let current = self
                .state
                .cells
                .iter()
                .find(|cell| Some(&cell.id) == run.cell.as_ref());
            let mut lines = source_choice(
                "Original code",
                &run.source,
                "Updated code",
                current.map_or("(cell deleted)", |cell| cell.source.as_str()),
            );
            lines.push(Line::styled(
                "Choose :resolve submitted, :resolve current, or :resolve cancel.",
                ACTION,
            ));
            insert_before(screen, lines)?;
        }
        self.reviewed_pause = pause.cloned();
        Ok(())
    }

    fn run_index(&self) -> Result<Vec<RunEntry>> {
        match self.request(Request::RunIndex)? {
            Reply::RunIndex(entries) => Ok(entries),
            _ => bail!("Could not read the run list."),
        }
    }

    fn resolve_run(&self, value: &str) -> Result<String> {
        let Some(number) = value.strip_prefix('#') else {
            return Ok(value.to_owned());
        };
        let entry = number.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
        let index = self.run_index()?;
        entry
            .and_then(|n| index.get(n))
            .map(|row| row.id.clone())
            .ok_or_else(|| anyhow::anyhow!("Choose a run number from :history."))
    }

    fn run_header(&mut self, id: &str, lines: &mut Vec<Line<'static>>) -> Result<()> {
        if !self.started.insert(id.into()) {
            return Ok(());
        }
        let Reply::Run(Run { cell, source, .. }) =
            self.request(Request::GetRun { id: id.into() })?
        else {
            bail!("Could not read the run.");
        };
        let title = if let Some(index) = cell
            .as_ref()
            .and_then(|id| self.state.cells.iter().position(|c| c.id == *id))
        {
            format!("In [{}]", index + 1)
        } else if cell.is_some() {
            "In [deleted cell]".into()
        } else {
            "Scratch run".into()
        };
        lines.push(Line::styled(title, EMPHASIS));
        lines.extend(text_lines(&source, Style::default()));
        Ok(())
    }

    fn stream(&mut self, id: &str, output: &Output, lines: &mut Vec<Line<'static>>) {
        let is_stream = matches!(output.kind.as_str(), "stream" | "stdout" | "stderr");
        if !is_stream {
            self.flush_stream(id, lines);
            lines.extend(output_lines(output));
            return;
        }
        let name = output.name.clone().or_else(|| Some(output.kind.clone()));
        if self.streams.get(id).is_some_and(|(old, _, _)| *old != name) {
            self.flush_stream(id, lines);
        }
        let (_, buffer, style) = self
            .streams
            .entry(id.into())
            .or_insert_with(|| (name.clone(), String::new(), stream_style(name.as_deref())));
        if let Some(text) = &output.text {
            buffer.push_str(text);
        }
        if let Some(end) = buffer.rfind('\n') {
            let complete = &buffer[..=end];
            lines.extend(output::styled_lines(
                complete,
                stream_style(name.as_deref()),
                style,
            ));
            buffer.drain(..=end);
        }
    }

    fn flush_stream(&mut self, id: &str, lines: &mut Vec<Line<'static>>) {
        if let Some((name, text, mut style)) = self.streams.remove(id) {
            lines.extend(output::styled_lines(
                &text,
                stream_style(name.as_deref()),
                &mut style,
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
        Ok(())
    }

    fn activate(&mut self, target: Option<Target>, insert: bool, insert_at: Option<usize>) {
        self.editor = Editor::new(
            target.as_ref().map_or("", |target| target.base.as_str()),
            insert,
        );
        self.target = target;
        self.insert_at = insert_at;
        self.focus = Focus::Input;
        self.conflict = None;
    }

    fn navigate(&mut self, id: Option<String>) {
        let id = id.or_else(|| self.state.cells.last().map(|cell| cell.id.clone()));
        let target = id
            .as_ref()
            .and_then(|id| self.state.cells.iter().find(|cell| cell.id == *id))
            .map(Target::from);
        self.activate(target, false, None);
        self.focus = Focus::Cells {
            id,
            deleting: false,
        };
    }

    fn publish(&mut self, run: bool) -> Result<Option<String>> {
        let mut source = self.editor.source();
        let expected = self.target.clone();
        if let Some(target) = &expected {
            self.state = snapshot(&self.client)?;
            let Some(cell) = self.state.cells.iter().find(|cell| cell.id == target.id) else {
                bail!("This cell was deleted. Use :keep to copy your draft into a new cell.");
            };
            let published = Target::from(cell);
            if published.revision != target.revision {
                if source == target.base {
                    source = published.base.clone();
                } else {
                    source = match merge_sources(&target.base, &source, &published.base) {
                        Ok(merged) => merged,
                        Err(_) => {
                            self.conflict = Some(published);
                            bail!(
                                "Choose :ours for your edits, :theirs for the latest code, or :keep for a new cell."
                            );
                        }
                    };
                }
                self.target = Some(published.clone());
                self.editor.sync(
                    &source,
                    self.editor.cursor(),
                    self.editor.mode() == Mode::Insert,
                );
            }
        }
        let request_id = run.then(|| uuid::Uuid::new_v4().simple().to_string());
        let request = if let Some(target) = self.target.clone() {
            if source == target.base {
                let Some(request_id) = request_id else {
                    return Ok(Some(target.id));
                };
                Request::Run {
                    cell: target.id,
                    revision: target.revision,
                    request_id,
                }
            } else {
                Request::Edit {
                    cell: target.id,
                    revision: target.revision,
                    source,
                    run: request_id,
                }
            }
        } else {
            if source.trim().is_empty() {
                return Ok(None);
            }
            Request::Add {
                kind: CellKind::Code,
                source,
                index: self.insert_at,
                run: request_id,
            }
        };
        let id = match self.request(request)? {
            Reply::Cell(cell) => Some(cell.id),
            Reply::Run(run) => run.cell,
            _ => bail!("Could not confirm the cell edit."),
        };
        self.state = snapshot(&self.client)?;
        self.target = id
            .as_ref()
            .and_then(|id| self.state.cells.iter().find(|cell| cell.id == *id))
            .map(Target::from);
        self.send_draft()?;
        Ok(id)
    }

    fn save(&mut self, path: Option<PathBuf>, overwrite: bool) -> Result<()> {
        self.publish(false)?;
        self.state = snapshot(&self.client)?;
        let Reply::Saved { path, .. } = self.request(Request::Save {
            revision: self.state.revision,
            path,
            overwrite,
        })?
        else {
            bail!("Could not confirm the save. Keep the notebook open.");
        };
        self.state = snapshot(&self.client)?;
        self.notice = format!(
            "Saved {}",
            path.file_name().unwrap_or_default().to_string_lossy()
        );
        Ok(())
    }

    fn require_close(&self) -> Result<()> {
        ensure!(self.draft().is_none(), "Unsaved draft. Use :w or :q!.");
        if self.state.lifetime == Lifetime::Editor && self.state.editor_count <= 1 {
            ensure!(!self.state.dirty(), "Unsaved changes. Use :w or :q!.");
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
        self.target = draft
            .cell
            .zip(draft.base_revision)
            .map(|(id, revision)| Target {
                id,
                revision,
                base: draft.base,
            });
        self.editor = Editor::new(&draft.source, true);
        self.focus = Focus::Input;
        self.notice = "Recovered draft".into();
        self.send_draft()
    }

    fn open_command(&mut self) {
        let previous = std::mem::replace(&mut self.focus, Focus::Input);
        self.focus = Focus::Command(String::new(), Box::new(previous));
    }

    fn command(&mut self, command: String, screen: &mut Screen) -> Result<bool> {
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
                )?;
                if name.starts_with("wq") {
                    self.require_close()?;
                    return Ok(true);
                }
            }
            "q" => {
                self.state = snapshot(&self.client)?;
                self.require_close()?;
                return Ok(true);
            }
            "q!" => {
                self.request(Request::CloseEditor { discard: true })?;
                return Ok(true);
            }
            "e" | "new" => {
                ensure!(name == "new" || !argument.is_empty(), "Use :e path.tb");
                self.require_close()?;
                let path = (!argument.is_empty()).then(|| Path::new(argument));
                let mut notebook = Self::open(path, None)?;
                notebook.show_existing(screen)?;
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
                self.state = snapshot(&self.client)?;
                self.activate_recovered()?;
            }
            "history" => {
                let Reply::Runs(runs) = self.request(Request::Runs)? else {
                    bail!("Could not load run history.");
                };
                let mut lines = Vec::new();
                let catalog = self.run_index()?;
                let numbers = cell_numbers(&self.state);
                for (index, run) in runs.iter().enumerate() {
                    let entry = &catalog[index];
                    let label = run_label(entry, &numbers, self.attachment.id());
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
                    lines.push(Line::styled(
                        format!("#{} · {label} · {state}", index + 1),
                        EMPHASIS,
                    ));
                    lines.extend(text_lines(&run.source, Style::default()));
                    for output in &run.outputs {
                        lines.extend(output_lines(output));
                    }
                }
                for (index, _) in self.state.unknown_runs.iter().enumerate() {
                    lines.push(Line::styled(
                        format!("Unconfirmed run {} · Unknown outcome", index + 1),
                        WARNING,
                    ));
                }
                if lines.is_empty() {
                    lines.push(Line::raw("No runs in this session"));
                }
                insert_before(screen, lines)?;
            }
            "queue" => {
                let entries = self.run_index()?;
                let numbers = cell_numbers(&self.state);
                let mut lines = Vec::new();
                if let Some(pause) = &self.state.pause {
                    lines.push(Line::styled(
                        format!("Queue paused · {}", pause_label(pause.reason)),
                        WARNING,
                    ));
                }
                let pending: HashSet<_> = self.state.pending.iter().collect();
                for (index, entry) in entries.iter().enumerate() {
                    let status = if self.state.active.as_ref() == Some(&entry.id) {
                        "Running"
                    } else if pending.contains(&entry.id) {
                        "Queued"
                    } else {
                        continue;
                    };
                    let label = run_label(entry, &numbers, self.attachment.id());
                    lines.push(Line::raw(format!("#{} · {status} · {label}", index + 1)));
                }
                if lines.is_empty() {
                    lines.push(Line::raw("No active or queued runs"));
                }
                insert_before(screen, lines)?;
            }
            "resume" | "resolve" => {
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
                        "submitted" => Resolution::Submitted,
                        "current" => Resolution::Current,
                        "cancel" => Resolution::Cancel,
                        _ => bail!("Use :resolve submitted, :resolve current, or :resolve cancel"),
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
                ensure!(
                    !argument.is_empty(),
                    "Use :cancel #N. See :queue for run numbers."
                );
                self.request(Request::Cancel {
                    id: self.resolve_run(argument)?,
                })?;
            }
            "discard" => {
                self.state = snapshot(&self.client)?;
                let target = self
                    .target
                    .as_ref()
                    .and_then(|target| self.state.cells.iter().find(|cell| cell.id == target.id))
                    .map(Target::from);
                self.activate(target, false, None);
                self.send_draft()?;
                self.notice = "Draft discarded".into();
            }
            "ours" | "theirs" => {
                let published = self
                    .conflict
                    .take()
                    .ok_or_else(|| anyhow::anyhow!("No edit conflict"))?;
                if name == "theirs" {
                    self.activate(Some(published), false, None);
                } else {
                    self.target = Some(published);
                    self.publish(false)?;
                }
            }
            "keep" => {
                if argument.is_empty() {
                    let source = self.editor.source();
                    self.activate(None, true, None);
                    self.editor.sync(&source, source.len(), true);
                    self.publish(false)?;
                } else {
                    self.request(Request::Keep {
                        id: self.resolve_run(argument)?,
                    })?;
                }
            }
            "help" => {
                insert_before(
                    screen,
                    vec![
                        Line::raw(
                            "Ctrl+Enter / Ctrl+J  Run · Ctrl+C  Interrupt · Ctrl+D  Navigate",
                        ),
                        Line::raw(
                            "j/k  Select · Enter  Edit · a/b  Insert below/above · dd  Delete",
                        ),
                        Line::raw(
                            ":w [path]  Save · :wq  Save and quit · :q  Quit · :q!  Force quit",
                        ),
                        Line::raw(":e path  Open · :new  New notebook · :recent  Recent notebooks"),
                        Line::raw(
                            ":queue  Waiting runs · :resume  Resume after failure · :history  All runs",
                        ),
                        Line::raw(":resolve submitted|current|cancel  Choose queued code"),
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
            _ => bail!("Unknown command :{name}. Use :help."),
        }
        Ok(false)
    }

    fn key(&mut self, key: KeyEvent, screen: &mut Screen) -> Result<KeyResult> {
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
        if ctrl && key.code == KeyCode::Char('c') && !matches!(self.focus, Focus::Command(..)) {
            if let Some(id) = self.state.active.clone() {
                self.request(Request::Interrupt { id })?;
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

        self.notice.clear();
        let focus = std::mem::replace(&mut self.focus, Focus::Input);
        let exit = match focus {
            Focus::Input => {
                match (key.code, ctrl, self.editor.mode()) {
                    (KeyCode::Enter | KeyCode::Char('j'), true, _) => {
                        if self.publish(true)?.is_some() {
                            self.activate(None, true, None);
                        }
                    }
                    (KeyCode::Char('d'), true, Mode::Normal) => {
                        let id = self.publish(false)?;
                        self.navigate(id);
                    }
                    (KeyCode::Char(':'), false, Mode::Normal) => {
                        self.open_command();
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
                    .and_then(|id| self.state.cells.iter().position(|c| c.id == *id));
                match (key.code, ctrl) {
                    (KeyCode::Char(':'), false) => self.open_command(),
                    (KeyCode::Enter | KeyCode::Char('j'), true) => {
                        self.publish(true)?;
                    }
                    (KeyCode::Enter, false) => {
                        self.activate(self.target.clone(), id.is_none(), None)
                    }
                    (KeyCode::Char('a' | 'b'), false) => {
                        let after = usize::from(key.code == KeyCode::Char('a'));
                        self.activate(None, true, Some(at.map_or(0, |index| index + after)));
                    }
                    (KeyCode::Up | KeyCode::Down | KeyCode::Char('j' | 'k' | 'G'), false) => {
                        let last = self.state.cells.len().saturating_sub(1);
                        let next = match key.code {
                            KeyCode::Up | KeyCode::Char('k') => {
                                at.unwrap_or(last).saturating_sub(1)
                            }
                            KeyCode::Char('G') => last,
                            _ => at.map_or(0, |index| (index + 1).min(last)),
                        };
                        self.navigate(self.state.cells.get(next).map(|cell| cell.id.clone()));
                    }
                    (KeyCode::Char('d'), false) if deleting => {
                        if let Some(target) = &self.target {
                            self.request(Request::Delete {
                                cell: target.id.clone(),
                                revision: target.revision,
                            })?;
                            self.state = snapshot(&self.client)?;
                            self.navigate(
                                self.state
                                    .cells
                                    .get(at.unwrap_or(0))
                                    .map(|cell| cell.id.clone()),
                            );
                        }
                    }
                    (KeyCode::Char('d'), false) => self.focus = Focus::Cells { id, deleting: true },
                    (KeyCode::Esc | KeyCode::Char('i'), false) => self.activate(None, true, None),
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
                        self.require_close()?;
                        let mut notebook = Self::open(Some(&paths[index]), None)?;
                        notebook.show_existing(screen)?;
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
                self.request(Request::Recover { restore })?;
                self.state = snapshot(&self.client)?;
                if restore && !self.state.recovered_drafts.is_empty() {
                    self.activate_recovered()?;
                } else if restore {
                    self.notice = "Recovered notebook".into();
                }
                self.show_existing(screen)?;
                if restore && !self.state.unknown_runs.is_empty() {
                    insert_before(
                        screen,
                        vec![Line::styled(
                            "A previous run has an unknown outcome. Use :history for details.",
                            WARNING,
                        )],
                    )?;
                }
                false
            }
        };
        Ok(KeyResult { exit, redraw: true })
    }
}

fn analyze_focus(notebook: &mut Notebook) {
    if let Focus::Cells { id, .. } = &notebook.focus {
        let current = id
            .as_ref()
            .and_then(|id| notebook.state.cells.iter().find(|cell| cell.id == *id));
        if current.is_none_or(|cell| {
            notebook
                .target
                .as_ref()
                .is_none_or(|target| target.revision != cell.revision)
        }) {
            notebook.navigate(current.map(|cell| cell.id.clone()));
        }
    }
}

fn snapshot(client: &Client) -> Result<Snapshot> {
    let Reply::Snapshot(snapshot) = client
        .call(Request::Snapshot)
        .and_then(Reply::checked)
        .map_err(|error| anyhow::anyhow!(Action::Open.message(&error)))?
    else {
        bail!("Could not read the notebook.");
    };
    Ok(snapshot)
}

fn source_choice(first: &str, original: &str, second: &str, updated: &str) -> Vec<Line<'static>> {
    let mut lines = vec![Line::styled(first.to_owned(), EMPHASIS)];
    lines.extend(text_lines(original, MUTED));
    lines.push(Line::styled(second.to_owned(), EMPHASIS));
    lines.extend(text_lines(updated, Style::default()));
    lines
}

fn cell_numbers(state: &Snapshot) -> HashMap<&str, usize> {
    state
        .cells
        .iter()
        .enumerate()
        .map(|(index, cell)| (cell.id.as_str(), index + 1))
        .collect()
}

fn run_label(entry: &RunEntry, numbers: &HashMap<&str, usize>, own_id: &str) -> String {
    let target = entry.cell.as_ref().map_or_else(
        || "Scratch".into(),
        |id| {
            numbers
                .get(id.as_str())
                .map_or_else(|| "Deleted cell".into(), |index| format!("Cell {index}"))
        },
    );
    format!(
        "{target} · {}",
        visible_text(actor_label(&entry.actor, own_id))
    )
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

fn visible_text(text: &str) -> String {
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
        WARNING
    } else {
        Style::default()
    }
}

fn stream_lines(name: Option<&str>, text: &str) -> Vec<Line<'static>> {
    let base = stream_style(name);
    let mut style = base;
    output::styled_lines(text, base, &mut style)
}

fn output_lines(output: &Output) -> Vec<Line<'static>> {
    let mut lines = if !output.traceback.is_empty() {
        stream_lines(Some("stderr"), &output.traceback.join(""))
    } else if let Some(text) = output
        .text
        .as_deref()
        .or_else(|| output.data.get("text/plain").map(String::as_str))
    {
        stream_lines(output.name.as_deref().or(Some(&output.kind)), text)
    } else {
        Vec::new()
    };
    if output.data.contains_key("image/png") {
        lines.push(Line::styled(
            "PNG image · inspect in the Mac app or export from the CLI",
            MUTED,
        ));
    }
    lines
}

fn insert_before(screen: &mut Screen, lines: Vec<Line<'static>>) -> Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    screen.autoresize()?;
    let width = screen.size()?.width.max(1) as usize;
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
        screen.insert_before(batch.len() as u16, |buffer| {
            Paragraph::new(batch.to_vec()).render(buffer.area, buffer);
        })?;
    }
    Ok(())
}

fn editor_lines(editor: &Editor, width: u16) -> (Vec<Line<'static>>, usize, usize) {
    let source = editor.source();
    let selection = editor.selection();
    let width = usize::from(width.max(1));
    let mut lines = Vec::new();
    let mut spans = Vec::<Span<'static>>::new();
    let (mut column, mut row) = (0, 0);
    let mut cursor = (0, 0);
    for (offset, character) in source
        .char_indices()
        .chain(std::iter::once((source.len(), '\n')))
    {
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
                Style::new().add_modifier(Modifier::REVERSED)
            } else {
                Style::default()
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

fn draw(screen: &mut Screen, notebook: &mut Notebook) -> Result<Rect> {
    let frame = screen.draw(|frame| {
        let area = frame.area();
        if area.height == 0 || area.width == 0 {
            return;
        }
        let name = notebook
            .state
            .path
            .as_deref()
            .and_then(Path::file_name)
            .map_or_else(
                || "Untitled".into(),
                |name| name.to_string_lossy().into_owned(),
            );
        let mark = if notebook.state.dirty() || notebook.draft().is_some() {
            " *"
        } else {
            ""
        };
        let activity = if let Some(pause) = &notebook.state.pause {
            format!(
                "  ·  Queue paused: {}  ·  :queue",
                pause_label(pause.reason)
            )
        } else if notebook.state.active.is_some() {
            format!("  ·  Running  ·  {} waiting", notebook.state.pending.len())
        } else if !notebook.state.pending.is_empty() {
            format!("  ·  {} waiting", notebook.state.pending.len())
        } else {
            String::new()
        };
        frame.render_widget(
            Line::from(vec![
                Span::styled(visible_text(&format!("{name}{mark}")), EMPHASIS),
                Span::styled(
                    activity,
                    if notebook.state.pause.is_some() {
                        WARNING
                    } else {
                        MUTED
                    },
                ),
            ]),
            Rect::new(area.x, area.y, area.width, 1),
        );
        if area.height == 1 {
            return;
        }
        let edit = Rect::new(
            area.x,
            area.y + 1,
            area.width,
            area.height.saturating_sub(2),
        );
        let footer = Rect::new(area.x, area.bottom() - 1, area.width, 1);
        let (mut lines, cursor_x, cursor_y) = editor_lines(&notebook.editor, edit.width);
        if edit.height > 0 {
            match &notebook.focus {
                Focus::Recent { paths, index } => {
                    let start = index.saturating_sub(usize::from(edit.height).saturating_sub(1));
                    lines = paths
                        .iter()
                        .enumerate()
                        .skip(start)
                        .map(|(position, path)| {
                            let style = if position == *index {
                                ACTION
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
                    frame.render_widget(Paragraph::new(lines), edit);
                }
                Focus::Recovery => frame.render_widget(
                    Paragraph::new("Restore the unsaved notebook from the previous session?"),
                    edit,
                ),
                _ => {
                    notebook
                        .editor
                        .set_viewport(edit.width as usize, edit.height as usize);
                    let offset = cursor_y.saturating_sub(edit.height as usize - 1);
                    frame.render_widget(Paragraph::new(lines).scroll((offset as u16, 0)), edit);
                    if matches!(notebook.focus, Focus::Input) && notebook.editor.prompt().is_none()
                    {
                        frame.set_cursor_position(Position::new(
                            edit.x + cursor_x as u16,
                            edit.y + (cursor_y - offset) as u16,
                        ));
                    }
                }
            }
        }
        let (text, style, show_cursor) = match &notebook.focus {
            Focus::Command(text, _) => (format!(":{text}"), ACTION, true),
            Focus::Recovery => ("y Restore  n Discard  Esc Close".into(), ACTION, false),
            _ if !notebook.notice.is_empty() => (notebook.notice.clone(), WARNING, false),
            Focus::Recent { .. } => ("↑/↓ Select  Enter Open  Esc Close".into(), MUTED, false),
            Focus::Cells { id, deleting } => {
                let label = id
                    .as_ref()
                    .and_then(|id| notebook.state.cells.iter().position(|cell| cell.id == *id))
                    .map_or_else(
                        || "No cells".into(),
                        |position| {
                            format!("Cell {} of {}", position + 1, notebook.state.cells.len())
                        },
                    );
                let keys = if *deleting {
                    "d Delete cell"
                } else {
                    "j/k Select  Enter Edit  a/b Add  :help"
                };
                (format!("{label}  ·  {keys}"), MUTED, false)
            }
            Focus::Input => {
                if let Some((label, text)) = notebook.editor.prompt() {
                    (format!("{label}{text}"), ACTION, true)
                } else {
                    let label = match notebook.editor.mode() {
                        Mode::Insert => "Insert",
                        Mode::Visual => "Visual",
                        _ => "Normal",
                    };
                    let target = notebook
                        .target
                        .as_ref()
                        .and_then(|target| {
                            notebook
                                .state
                                .cells
                                .iter()
                                .position(|cell| cell.id == target.id)
                        })
                        .map_or_else(
                            || "New cell".into(),
                            |position| format!("Cell {}", position + 1),
                        );
                    (
                        format!(
                            "{label}  ·  {target}  ·  Ctrl+Enter Run  ·  {}",
                            if notebook.editor.mode() == Mode::Normal {
                                "Ctrl+D Cells"
                            } else {
                                "Esc Normal"
                            }
                        ),
                        MUTED,
                        false,
                    )
                }
            }
        };
        let text = visible_text(&text);
        if show_cursor {
            frame.set_cursor_position(Position::new(
                footer.x + text.width().min(usize::from(footer.width - 1)) as u16,
                footer.y,
            ));
        }
        frame.render_widget(Line::styled(text, style), footer);
    })?;
    Ok(frame.area)
}

pub fn run(path: Option<PathBuf>, python: Option<PathBuf>) -> Result<()> {
    ensure!(
        std::io::stdin().is_terminal() && stdout().is_terminal(),
        "the notebook editor requires a terminal"
    );
    let mut notebook = Notebook::open(path.as_deref(), python.as_deref())?;
    let _guard = TerminalGuard::enter()?;
    let mut screen = Terminal::with_options(
        CrosstermBackend::new(stdout()),
        TerminalOptions {
            viewport: Viewport::Inline(HEIGHT),
        },
    )?;
    if !notebook.state.recovery_available {
        notebook.show_existing(&mut screen)?;
        notebook.review_pause(&mut screen)?;
    }
    let mut dirty = true;
    let mut check_draft = false;
    let result = (|| -> Result<()> {
        loop {
            if notebook.last_activity.elapsed() >= POLL {
                notebook.last_activity = Instant::now();
                match notebook.refresh(&mut screen).and_then(|updated| {
                    if std::mem::take(&mut check_draft) {
                        notebook.send_draft()?;
                    }
                    Ok(updated)
                }) {
                    Ok(updated) => dirty |= updated,
                    Err(error) if notebook.notice != error.to_string() => {
                        notebook.notice = error.to_string();
                        dirty = true;
                    }
                    Err(_) => {}
                }
            }
            if dirty {
                draw(&mut screen, &mut notebook)?;
                dirty = false;
            }
            if !event::poll(POLL.saturating_sub(notebook.last_activity.elapsed()))? {
                continue;
            }
            let input = event::read()?;
            check_draft |= matches!(input, Event::Key(_) | Event::Paste(_));
            match input {
                Event::Key(key) => match notebook.key(key, &mut screen) {
                    Ok(result) if result.exit => break,
                    Ok(result) => dirty |= result.redraw,
                    Err(error) => {
                        if let Some(latest) = &notebook.conflict {
                            insert_before(
                                &mut screen,
                                source_choice(
                                    "Your edits",
                                    &notebook.editor.source(),
                                    "Latest code",
                                    &latest.base,
                                ),
                            )?;
                        }
                        notebook.notice = error.to_string();
                        dirty = true;
                    }
                },
                Event::Paste(text) => {
                    match &mut notebook.focus {
                        Focus::Input => {
                            if notebook.editor.insert_text(&text).is_err() {
                                notebook.notice = "Could not paste into this cell.".into();
                            }
                        }
                        Focus::Command(command, _) => command.push_str(text.trim()),
                        _ => {}
                    }
                    dirty = true;
                }
                Event::Resize(_, _) => dirty = true,
                _ => {}
            }
        }
        Ok(())
    })();
    let area = screen.get_frame().area();
    let _ = screen.clear();
    let _ = execute!(screen.backend_mut(), MoveTo(area.x, area.y), Show);
    result
}
