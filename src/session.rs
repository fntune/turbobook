use crate::{
    client::{self, Config},
    history::{self, History, JournalEdit, RequestKey},
    journal::{self, CellResult, Entry, Journal},
    protocol::*,
    storage::{self, Notebook, Recovery, StoredCell},
    worker::{Worker, WorkerEvent},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs,
    io::{BufReader, ErrorKind, Read},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{self, Receiver, Sender, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

mod stream;

type Response = std::result::Result<Reply, Fault>;

#[derive(Clone, Copy)]
enum CellMutation {
    Add,
    Edit,
    Delete,
    KeepScratch,
}

impl CellMutation {
    fn event(self) -> &'static str {
        match self {
            Self::Add => "cell_added",
            Self::Edit => "cell_edited",
            Self::Delete => "cell_deleted",
            Self::KeepScratch => "scratch_kept",
        }
    }
}

struct Fault {
    cause: Option<ErrorCause>,
    code: &'static str,
    message: String,
}

impl Fault {
    fn conflict(message: impl Into<String>) -> Self {
        Self {
            cause: None,
            code: "conflict",
            message: message.into(),
        }
    }
    fn changed(cause: ErrorCause, message: impl Into<String>) -> Self {
        Self {
            cause: Some(cause),
            ..Self::conflict(message)
        }
    }
    fn missing(message: impl Into<String>) -> Self {
        Self {
            cause: None,
            code: "not_found",
            message: message.into(),
        }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self {
            cause: None,
            code: "invalid",
            message: message.into(),
        }
    }
}

impl From<anyhow::Error> for Fault {
    fn from(error: anyhow::Error) -> Self {
        Self {
            cause: ErrorCause::from_error(&error),
            code: "session_error",
            message: format!("{error:#}"),
        }
    }
}

enum Message {
    Request(Envelope, SyncSender<Reply>, Receiver<()>),
    Detach(String),
    Worker(WorkerEvent),
    Subscribe {
        id: String,
        after: Option<Cursor>,
        subscriber: Arc<stream::Subscriber>,
    },
    ReadStream {
        after: u64,
        subscriber: Arc<stream::Subscriber>,
    },
    Unsubscribe(String),
}

struct LegacyEvent {
    event: Event,
    output_index: Option<usize>,
}

struct Session {
    config: Config,
    notebook: Notebook,
    edits: History,
    unchanged_edits: HashMap<String, (String, Reply)>,
    revisions: HashMap<String, u64>,
    results: HashMap<String, u64>,
    cell_output_generations: HashMap<String, u64>,
    loaded_output_generation: u64,
    revision: u64,
    saved: u64,
    execution_count: usize,
    file_hash: Option<String>,
    worker: Option<Worker>,
    worker_events: Sender<WorkerEvent>,
    active: Option<String>,
    runs: HashMap<String, Run>,
    run_actor_kinds: HashMap<String, ActorKind>,
    order: Vec<String>,
    pending: VecDeque<String>,
    pause: Option<Pause>,
    approved_source: Option<String>,
    requests: HashMap<String, (Request, String)>,
    kept: HashMap<String, String>,
    editors: HashMap<String, ActorKind>,
    was_attached: bool,
    drafts: BTreeMap<String, Draft>,
    recovered_drafts: Vec<Draft>,
    recovery_path: PathBuf,
    recovery: Option<Recovery>,
    journal: Journal,
    checkpoint_required: bool,
    unknown_runs: Vec<String>,
    events: VecDeque<LegacyEvent>,
    replay: stream::Replay,
    output_cache: stream::OutputCache,
    sequence: u64,
    stop: bool,
    discard: bool,
}

pub(crate) fn serve(config: Config, listener: UnixListener) -> Result<()> {
    let (sender, commands) = mpsc::channel();
    let incoming = sender.clone();
    thread::spawn(move || {
        for stream in listener.incoming().map_while(std::result::Result::ok) {
            let incoming = incoming.clone();
            thread::spawn(move || {
                let _ = handle_connection(stream, &incoming);
            });
        }
    });
    let (worker_events, events) = mpsc::channel();
    thread::spawn(move || {
        for event in events {
            if sender.send(Message::Worker(event)).is_err() {
                break;
            }
        }
    });
    let mut session = match Session::load(config, worker_events) {
        Ok(session) => session,
        Err(err) => {
            if let Ok(Message::Request(_, response, sent)) =
                commands.recv_timeout(Duration::from_secs(3))
            {
                let _ = response.send(Reply::Error {
                    cause: ErrorCause::from_error(&err),
                    code: "open_failed".into(),
                    message: format!("{err:#}"),
                });
                let _ = sent.recv_timeout(Duration::from_secs(1));
            }
            return Err(err);
        }
    };
    session.run(commands);
    let _registry = client::registry_lock(&session.config.root)?;
    if let Some(path) = &session.config.path {
        let binding = client::binding(&session.config.root, path);
        if storage::read_optional::<String>(&binding)?.as_deref() == Some(&session.config.id) {
            storage::remove(&binding)?;
        }
    }
    Ok(())
}

fn handle_connection(stream: UnixStream, incoming: &Sender<Message>) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream);
    let Some(request): Option<Envelope> = client::receive(&mut reader)? else {
        return Ok(());
    };
    if request.version == STREAM_PROTOCOL_VERSION
        && request.actor.len() <= 256
        && let Request::Subscribe { after } = request.request
    {
        return stream::serve_subscription(reader, incoming, after);
    }
    let actor = matches!(request.request, Request::Attach | Request::AttachAs { .. })
        .then(|| request.actor.clone());
    let (respond, reply) = mpsc::sync_channel(1);
    let (signal, sent) = mpsc::channel();
    incoming
        .send(Message::Request(request, respond, sent))
        .map_err(|_| anyhow::anyhow!("session is closed"))?;
    let reply = reply.recv_timeout(Duration::from_secs(20))?;
    let accepted = !matches!(&reply, Reply::Error { .. });
    let sent = client::send(reader.get_mut(), &reply);
    let _ = signal.send(());
    if let Some(actor) = actor.filter(|_| accepted) {
        if sent.is_ok() {
            reader.get_mut().set_read_timeout(None)?;
            let _ = reader.read(&mut [0]);
        }
        let _ = incoming.send(Message::Detach(actor));
    }
    sent
}

fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn read_at(path: Option<&Path>) -> Result<(Notebook, Option<String>)> {
    let Some(path) = path else {
        return Ok((Notebook::default(), None));
    };
    match path.metadata() {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok((Notebook::default(), None)),
        _ => {
            let (notebook, hash) = storage::read_notebook(path)?;
            Ok((notebook, Some(hash)))
        }
    }
}

fn recovery_path(config: &Config, path: Option<&Path>) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let key = path
        .map(|path| storage::digest(path.as_os_str().as_bytes()))
        .unwrap_or_else(|| config.id.clone());
    Ok(storage::recovery_dir()?.join(format!("{key}.json")))
}

impl Session {
    fn load(config: Config, worker_events: Sender<WorkerEvent>) -> Result<Self> {
        let (notebook, file_hash) = read_at(config.path.as_deref())?;
        let revisions = notebook
            .cells
            .iter()
            .map(|cell| (cell.id.clone(), cell.source_revision()))
            .collect();
        let recovery_path = recovery_path(&config, config.path.as_deref())?;
        let edits = history::read(config.path.as_deref(), file_hash.as_deref())?;
        let mut recovery = journal::read(&recovery_path, &notebook, file_hash.as_deref(), &edits)?;
        if recovery.as_ref().is_some_and(|record| {
            record.next_hash.is_some()
                && record.next_hash == file_hash
                && record.drafts.is_empty()
                && record.active.is_none()
                && record.unknown_runs.is_empty()
        }) {
            storage::remove(&recovery_path)?;
            recovery = None;
        }
        let mut unknown_runs = recovery
            .as_ref()
            .map(|entry| entry.unknown_runs.clone())
            .unwrap_or_default();
        if let Some(run) = recovery.as_ref().and_then(|entry| entry.active.clone())
            && !unknown_runs.contains(&run)
        {
            unknown_runs.push(run);
        }
        if file_hash.is_some()
            && let Some(path) = &config.path
        {
            let _ = storage::add_recent(path);
        }
        Ok(Self {
            config,
            notebook,
            edits: edits.into(),
            unchanged_edits: HashMap::new(),
            revisions,
            results: HashMap::new(),
            cell_output_generations: HashMap::new(),
            loaded_output_generation: 0,
            revision: 1,
            saved: 1,
            execution_count: 0,
            file_hash,
            worker: None,
            worker_events,
            active: None,
            runs: HashMap::new(),
            run_actor_kinds: HashMap::new(),
            order: vec![],
            pending: VecDeque::new(),
            pause: None,
            approved_source: None,
            requests: HashMap::new(),
            kept: HashMap::new(),
            editors: HashMap::new(),
            was_attached: false,
            drafts: BTreeMap::new(),
            recovered_drafts: vec![],
            recovery_path,
            recovery,
            journal: Journal::default(),
            checkpoint_required: false,
            unknown_runs,
            events: VecDeque::new(),
            replay: stream::Replay::default(),
            output_cache: stream::OutputCache::default(),
            sequence: 0,
            stop: false,
            discard: false,
        })
    }

    fn run(&mut self, commands: Receiver<Message>) {
        let attach_deadline = Instant::now() + Duration::from_secs(20);
        while !self.stop {
            let next = if self.config.lifetime == Lifetime::Editor && !self.was_attached {
                commands.recv_timeout(attach_deadline.saturating_duration_since(Instant::now()))
            } else {
                commands
                    .recv()
                    .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
            };
            match next {
                Ok(Message::Request(request, response, sent)) => {
                    let reply = if request.version == 1 && request.actor.len() <= 256 {
                        self.request(request.request, &request.actor)
                    } else {
                        Err(Fault::invalid("unsupported protocol or actor"))
                    };
                    if self.stop {
                        self.shutdown();
                    }
                    let reply = reply.unwrap_or_else(|fault| Reply::Error {
                        cause: fault.cause,
                        code: fault.code.into(),
                        message: fault.message,
                    });
                    let _ = response.send(reply);
                    if self.stop {
                        let _ = sent.recv_timeout(Duration::from_secs(1));
                    }
                    self.advance();
                }
                Ok(Message::Worker(event)) => {
                    self.on_worker(event);
                    self.advance();
                }
                Ok(Message::Detach(actor)) => {
                    if self.detach(&actor)
                        && self.config.lifetime == Lifetime::Editor
                        && self.editors.is_empty()
                    {
                        self.stop = true;
                    }
                }
                Ok(Message::Subscribe {
                    id,
                    after,
                    subscriber,
                }) => {
                    if !subscriber.is_closed() {
                        let batch = self.subscribe(id, after, subscriber.clone());
                        subscriber.respond(batch);
                    }
                }
                Ok(Message::ReadStream { after, subscriber }) => {
                    if !subscriber.is_closed() {
                        subscriber.respond(self.read_stream(after));
                    }
                }
                Ok(Message::Unsubscribe(id)) => self.replay.remove(&id),
                Err(mpsc::RecvTimeoutError::Timeout) => self.stop = true,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.replay.close();
        drop(self.worker.take());
        if self.discard {
            let _ = self.journal.clear(&self.recovery_path);
            self.discard = false;
        }
        let socket = self.config.root.join(format!("{}.sock", self.config.id));
        let _ = storage::remove(&socket);
    }

    fn request(&mut self, request: Request, actor: &str) -> Response {
        let (request, metadata) = match request {
            Request::EvalMetadata { source, request_id } => {
                (Request::Eval { source, request_id }, true)
            }
            Request::RunMetadata {
                cell,
                revision,
                request_id,
            } => (
                Request::Run {
                    cell,
                    revision,
                    request_id,
                },
                true,
            ),
            request => (request, false),
        };
        // Deduplicate before checking source revisions because a successful edit advances them.
        let key = match &request {
            Request::Add { run, .. } | Request::Edit { run, .. } => run.clone(),
            Request::Run { request_id, .. } | Request::Eval { request_id, .. } => {
                Some(request_id.clone())
            }
            _ => None,
        };
        let original = key.as_ref().map(|_| request.clone());
        if let Some(key) = &key {
            if key.is_empty() || key.len() > 256 {
                return Err(Fault::invalid("request ID must contain 1 to 256 bytes"));
            }
            if let Some((previous, id)) = self.requests.get(key) {
                if previous != &request {
                    return Err(Fault::conflict(
                        "request ID was already used with different input",
                    ));
                }
                return Ok(if metadata {
                    self.run_reply(id)?
                } else {
                    Reply::Run(self.runs[id].clone())
                });
            }
        }

        if self.recovery.is_some()
            && matches!(
                request,
                Request::ApplyEdit { .. }
                    | Request::Add { .. }
                    | Request::Edit { .. }
                    | Request::Delete { .. }
                    | Request::Run { .. }
                    | Request::Eval { .. }
                    | Request::Keep { .. }
                    | Request::Save { .. }
                    | Request::Draft { .. }
            )
        {
            return Err(Fault::conflict(
                "resolve pending notebook recovery before making changes",
            ));
        }
        let reply = self.apply(request, actor, None)?;
        if let (Some(key), Some(original), Reply::Run(run)) = (key, original, &reply) {
            self.requests.insert(key, (original, run.id.clone()));
        }
        if metadata && let Reply::Run(run) = &reply {
            self.run_reply(&run.id)
        } else {
            Ok(reply)
        }
    }

    fn submit_cell(&mut self, submission: CellSubmission, actor: &str) -> Response {
        let request = match submission {
            CellSubmission::Add { source, index, run } => Request::Add { source, index, run },
            CellSubmission::Edit {
                cell,
                revision,
                source,
                run,
            } => Request::Edit {
                cell,
                revision,
                source,
                run,
            },
            CellSubmission::Run {
                cell,
                revision,
                request_id,
            } => Request::Run {
                cell,
                revision,
                request_id,
            },
        };
        let (id, revision, source) = match self.request(request, actor)? {
            Reply::Cell(cell) => (cell.id, cell.revision, cell.source),
            Reply::Run(Run {
                cell: Some(id),
                revision: Some(revision),
                source,
                ..
            }) => (id, revision, source),
            _ => unreachable!("cell submission has a target and revision"),
        };
        Ok(Reply::AcceptedCell(AcceptedCell {
            cursor: self.cursor(),
            id,
            revision,
            source,
        }))
    }

    fn apply(&mut self, request: Request, actor: &str, edit_key: Option<RequestKey>) -> Response {
        let reply = match request {
            Request::AtNotebook {
                path,
                expected_session,
                request,
            } => {
                if self.config.path.as_ref() != Some(&path) {
                    return Err(Fault::conflict(
                        "session no longer owns the requested notebook",
                    ));
                }
                if expected_session
                    .as_ref()
                    .is_some_and(|id| id != &self.config.id)
                {
                    return Err(Fault::conflict(
                        "inline scope belongs to an earlier notebook session",
                    ));
                }
                if !matches!(
                    *request,
                    Request::ApplyEdit { .. }
                        | Request::NotebookCells { .. }
                        | Request::RunInline { .. }
                        | Request::RunMetadata { .. }
                        | Request::EvalMetadata { .. }
                        | Request::RunDetails { .. }
                        | Request::GetEdit { .. }
                ) {
                    return Err(Fault::invalid("unsupported notebook tool request"));
                }
                return self.request(*request, actor);
            }
            Request::ApplyEdit {
                request_id,
                operation,
            } => return self.apply_edit(request_id, operation, actor),
            Request::NotebookCells { cell } => {
                let cells = if let Some(id) = cell {
                    let cell = self
                        .notebook
                        .cells
                        .iter()
                        .find(|cell| cell.id == id)
                        .ok_or_else(|| Fault::missing("cell not found"))?;
                    vec![self.cell_state(cell)]
                } else {
                    self.notebook
                        .cells
                        .iter()
                        .map(|cell| self.cell_state(cell))
                        .collect()
                };
                Reply::NotebookCells {
                    revision: self.revision,
                    cells,
                }
            }
            Request::RunInline {
                cell,
                revision,
                base_revision,
                request_id,
            } => {
                // An accepted retry still refers to the original run after another client edits.
                if revision != base_revision && !self.requests.contains_key(&request_id) {
                    let own_edit = self.edits.latest(&cell).is_some_and(|change| {
                        change.kind == EditKind::Edit
                            && change.actor.id == actor
                            && change.before_revision == Some(base_revision)
                            && change.after_revision == Some(revision)
                    });
                    if !own_edit {
                        return Err(Fault::conflict(
                            "inline execution requires the captured revision or this turn's replacement",
                        ));
                    }
                }
                return self.request(
                    Request::RunMetadata {
                        cell,
                        revision,
                        request_id,
                    },
                    actor,
                );
            }
            Request::RunDetails { id } => {
                let run = self.get_run(&id)?;
                let Reply::RunPreview { outputs, .. } = self.run_preview(&id)? else {
                    unreachable!()
                };
                Reply::RunDetails {
                    run: self.run_state(run),
                    pause: self.pause_for_run(run),
                    outputs,
                }
            }
            Request::ListEdits {
                cell,
                before,
                limit,
            } => {
                if !(1..=100).contains(&limit) {
                    return Err(Fault::invalid("edit page size must be 1 to 100"));
                }
                Reply::Edits(
                    self.edits
                        .page(cell.as_deref(), before.as_deref(), limit)
                        .ok_or_else(|| Fault::missing("edit cursor not found"))?,
                )
            }
            Request::GetEdit { id } => Reply::Edit(
                self.edits
                    .get(&id)
                    .ok_or_else(|| Fault::missing("edit not found"))?
                    .detail
                    .clone(),
            ),
            Request::SubmitCell { submission } => self.submit_cell(submission, actor)?,
            Request::Ping => Reply::Ok,
            Request::Snapshot => Reply::Snapshot(self.snapshot()),
            Request::SnapshotIfChanged { event } => {
                if event == self.sequence {
                    Reply::Ok
                } else {
                    Reply::Snapshot(self.snapshot())
                }
            }
            Request::GetCell { id } => {
                let cell = self
                    .notebook
                    .cells
                    .iter()
                    .find(|cell| cell.id == id)
                    .ok_or_else(|| Fault::missing("cell not found"))?;
                Reply::Cell(self.cell_view(cell))
            }
            Request::GetCellRevision { id } => {
                let revision = self
                    .revisions
                    .get(&id)
                    .copied()
                    .ok_or_else(|| Fault::missing("cell not found"))?;
                Reply::CellRevision {
                    session: self.config.id.clone(),
                    id,
                    revision,
                }
            }
            Request::GetCellRevisionAt { number } => {
                let cell = number
                    .checked_sub(1)
                    .and_then(|index| self.notebook.cells.get(index))
                    .ok_or_else(|| Fault::missing("cell number is out of range"))?;
                Reply::CellRevision {
                    session: self.config.id.clone(),
                    id: cell.id.clone(),
                    revision: self.revisions[&cell.id],
                }
            }
            Request::NotebookPreviews => Reply::NotebookPreviews(self.notebook_previews()),
            Request::RunIndex => Reply::RunIndex(
                self.order
                    .iter()
                    .map(|id| {
                        let run = &self.runs[id];
                        RunEntry {
                            id: id.clone(),
                            cell: run.cell.clone(),
                            actor: Actor {
                                id: run.actor.clone(),
                                kind: self.run_actor_kinds[id],
                            },
                        }
                    })
                    .collect(),
            ),
            Request::Runs => {
                Reply::Runs(self.order.iter().map(|id| self.runs[id].clone()).collect())
            }
            Request::GetRun { id } => Reply::Run(self.get_run(&id)?.clone()),
            Request::WaitState { id } => {
                let run = self.get_run(&id)?.clone();
                let pause = self.pause_for_run(&run);
                Reply::WaitState { run, pause }
            }
            Request::WaitRunState { id } => self.run_reply(&id)?,
            Request::RunPreview { id } => self.run_preview(&id)?,
            Request::RunMetadata { .. } | Request::EvalMetadata { .. } => {
                unreachable!("run metadata uses the same submission as a run")
            }
            Request::Events { after } => {
                let start = self
                    .events
                    .front()
                    .map_or(self.sequence + 1, |entry| entry.event.sequence);
                if after.saturating_add(1) < start {
                    return Ok(Reply::Events(vec![Event {
                        sequence: self.sequence,
                        kind: "resync".into(),
                        run: None,
                        actor: None,
                        output: None,
                    }]));
                }
                Reply::Events(
                    self.events
                        .iter()
                        .filter(|entry| entry.event.sequence > after)
                        .take(64)
                        .map(|entry| {
                            let mut event = entry.event.clone();
                            if let (Some(index), Some(run)) = (entry.output_index, &event.run) {
                                event.output = Some(self.runs[run].outputs[index].clone());
                            }
                            event
                        })
                        .collect(),
                )
            }
            Request::Subscribe { .. } => {
                return Err(Fault::invalid("subscription needs the stream protocol"));
            }
            Request::OutputRange { target } => Reply::OutputRange(self.output_range(&target)?),
            Request::FetchOutput {
                owner,
                index,
                offset,
            } => Reply::OutputChunk(self.fetch_output(owner, index, offset)?),
            Request::Attach | Request::AttachAs { .. } => {
                let kind = match request {
                    Request::AttachAs { kind } => kind,
                    _ => ActorKind::Editor,
                };
                self.attach(actor, kind)?;
                Reply::Ok
            }
            Request::CloseEditor { discard } => {
                if !self.editors.contains_key(actor) {
                    return Err(Fault::invalid("editor attachment required"));
                }
                if self.config.lifetime == Lifetime::Editor && self.editors.len() == 1 {
                    self.discard = discard;
                    self.stop = true;
                } else if discard {
                    self.set_draft(actor, None)?;
                }
                self.detach(actor);
                Reply::Ok
            }
            Request::Add { source, index, run } => {
                let index = index.unwrap_or(self.notebook.cells.len());
                if index > self.notebook.cells.len() {
                    return Err(Fault::invalid("cell position is out of range"));
                }
                let view = self.insert(source, index);
                if let Err(error) =
                    self.change(CellMutation::Add, actor, &view.id, index, None, edit_key)
                {
                    self.notebook.cells.remove(index);
                    self.revisions.remove(&view.id);
                    return Err(error.into());
                }
                if run.is_some() {
                    Reply::Run(self.enqueue(Some(view.id), Some(view.revision), view.source, actor))
                } else {
                    Reply::Cell(view)
                }
            }
            Request::Edit {
                cell,
                revision,
                source,
                run,
            } => {
                let index = self.require_cell(&cell, revision)?;
                if self.notebook.cells[index].source != source {
                    let previous =
                        std::mem::replace(&mut self.notebook.cells[index].source, source);
                    self.revisions.insert(cell.clone(), revision + 1);
                    self.notebook.cells[index].set_source_revision(revision + 1);
                    if let Err(error) = self.change(
                        CellMutation::Edit,
                        actor,
                        &cell,
                        index,
                        Some((revision, &previous)),
                        edit_key,
                    ) {
                        self.notebook.cells[index].source = previous;
                        self.notebook.cells[index].set_source_revision(revision);
                        self.revisions.insert(cell, revision);
                        return Err(error.into());
                    }
                }
                let view = self.cell_view(&self.notebook.cells[index]);
                if run.is_some() {
                    Reply::Run(self.enqueue(Some(view.id), Some(view.revision), view.source, actor))
                } else {
                    Reply::Cell(view)
                }
            }
            Request::Delete { cell, revision } => {
                let index = self.require_cell(&cell, revision)?;
                let previous = self.notebook.cells.remove(index);
                self.revisions.remove(&cell);
                if let Err(error) = self.change(
                    CellMutation::Delete,
                    actor,
                    &cell,
                    index,
                    Some((revision, &previous.source)),
                    edit_key,
                ) {
                    self.notebook.cells.insert(index, previous);
                    self.revisions.insert(cell, revision);
                    return Err(error.into());
                }
                self.results.remove(&cell);
                self.kept.retain(|_, kept_cell| kept_cell != &cell);
                Reply::Ok
            }
            Request::Run { cell, revision, .. } => {
                let index = self.require_cell(&cell, revision)?;
                let source = self.notebook.cells[index].source.clone();
                Reply::Run(self.enqueue(Some(cell), Some(revision), source, actor))
            }
            Request::Eval { source, .. } => Reply::Run(self.enqueue(None, None, source, actor)),
            Request::Keep { id } => {
                if let Some(cell) = self.kept.get(&id) {
                    let cell = self
                        .notebook
                        .cells
                        .iter()
                        .find(|entry| &entry.id == cell)
                        .expect("kept cell");
                    return Ok(Reply::Cell(self.cell_view(cell)));
                }
                let run = self.get_run(&id)?.clone();
                if run.cell.is_some() || !run.started || run.outcome.is_none() {
                    return Err(Fault::invalid("only completed scratch runs can be kept"));
                }
                let mut cell = self.insert(run.source, self.notebook.cells.len());
                cell.outputs = run.outputs;
                cell.result_revision = Some(cell.revision);
                let stored = self.notebook.cells.last_mut().expect("added cell");
                stored.outputs = cell.outputs.clone();
                let submitter = Actor {
                    id: run.actor,
                    kind: self.run_actor_kinds[&id],
                };
                stored.record_result(cell.revision, &submitter);
                cell.result_actor = Some(submitter);
                let index = self.notebook.cells.len() - 1;
                if let Err(error) = self.change(
                    CellMutation::KeepScratch,
                    actor,
                    &cell.id,
                    index,
                    None,
                    None,
                ) {
                    self.notebook.cells.pop();
                    self.revisions.remove(&cell.id);
                    return Err(error.into());
                }
                self.kept.insert(id, cell.id.clone());
                Reply::Cell(cell)
            }
            Request::Cancel { id } => {
                self.cancel(&id, actor)?;
                Reply::Run(self.get_run(&id)?.clone())
            }
            Request::Interrupt { id } => {
                if self.active.as_deref() != Some(&id) {
                    return Err(Fault::conflict("run is not active"));
                }
                self.worker
                    .as_ref()
                    .context("Python interpreter is unavailable")?
                    .interrupt()?;
                self.emit("interrupt_requested", Some(&id), Some(actor), None);
                Reply::Ok
            }
            Request::Resume { pause } => {
                let current = self.require_pause(&pause)?;
                if current.reason == PauseReason::SourceChanged {
                    return Err(Fault::conflict(
                        "choose a source revision or cancel this run",
                    ));
                }
                self.pause = None;
                self.emit("queue_resumed", Some(&current.run), Some(actor), None);
                Reply::Ok
            }
            Request::Resolve {
                pause,
                choice,
                revision,
            } => {
                self.resolve(&pause, choice, revision, actor)?;
                Reply::Ok
            }
            Request::Save { revision, path } => self.save(revision, path.as_deref(), actor)?,
            Request::Draft { draft } => {
                if !self.editors.contains_key(actor) {
                    return Err(Fault::invalid("editor attachment required"));
                }
                self.set_draft(actor, draft)?;
                Reply::Ok
            }
            Request::Recover { restore } => {
                self.recover(restore)?;
                if restore {
                    self.loaded_output_generation = self.sequence + 1;
                    self.cell_output_generations.clear();
                }
                self.emit("recovery_resolved", None, Some(actor), None);
                if restore {
                    self.replay.invalidate();
                }
                Reply::Snapshot(self.snapshot())
            }
            Request::Stop { force } => {
                if !force
                    && (self.revision != self.saved
                        || self.recovery.is_some()
                        || !self.recovered_drafts.is_empty()
                        || !self.drafts.is_empty()
                        || self.active.is_some()
                        || !self.pending.is_empty())
                {
                    return Err(Fault::conflict(
                        "session has unsaved work or runs; save, wait, or use --force",
                    ));
                }
                self.discard = true;
                self.stop = true;
                Reply::Ok
            }
        };
        Ok(reply)
    }

    fn apply_edit(&mut self, key: String, operation: EditOperation, actor: &str) -> Response {
        if key.is_empty() || key.len() > 256 {
            return Err(Fault::invalid("request ID must contain 1 to 256 bytes"));
        }
        let id = storage::digest(&serde_json::to_vec(&(actor, key)).expect("strings serialize"));
        let hash = storage::digest(&serde_json::to_vec(&operation).expect("operation serializes"));
        let reused = || Fault::conflict("request ID was already used with different input");
        if let Some(previous) = self.edits.request(&id) {
            if previous
                .request
                .as_ref()
                .is_none_or(|request| request.input_hash != hash)
            {
                return Err(reused());
            }
            let change = &previous.detail.change;
            return Ok(Reply::EditApplied {
                cell: change.cell.clone(),
                revision: change.after_revision,
                edit: Some(change.id.clone()),
            });
        }
        if let Some((previous, reply)) = self.unchanged_edits.get(&id) {
            return if previous == &hash {
                Ok(reply.clone())
            } else {
                Err(reused())
            };
        }
        let (request, deleted) = match operation {
            EditOperation::Add { source } => (
                Request::Add {
                    source,
                    index: None,
                    run: None,
                },
                None,
            ),
            EditOperation::Edit {
                cell,
                revision,
                source,
            } => (
                Request::Edit {
                    cell,
                    revision,
                    source,
                    run: None,
                },
                None,
            ),
            EditOperation::Delete { cell, revision } => (
                Request::Delete {
                    cell: cell.clone(),
                    revision,
                },
                Some(cell),
            ),
        };
        let reply = self.apply(
            request,
            actor,
            Some(RequestKey {
                id: id.clone(),
                input_hash: hash.clone(),
            }),
        )?;
        let (cell, revision) = match reply {
            Reply::Cell(cell) => (cell.id, Some(cell.revision)),
            Reply::Ok => (deleted.expect("successful deletion"), None),
            _ => unreachable!("source mutation reply"),
        };
        let edit = self
            .edits
            .request(&id)
            .map(|record| record.detail.change.id.clone());
        let result = Reply::EditApplied {
            cell,
            revision,
            edit,
        };
        if matches!(result, Reply::EditApplied { edit: None, .. }) {
            self.unchanged_edits.insert(id, (hash, result.clone()));
        }
        Ok(result)
    }

    fn set_draft(&mut self, actor: &str, draft: Option<Draft>) -> Result<()> {
        if self.drafts.get(actor) == draft.as_ref() {
            return Ok(());
        }
        let recovered = draft
            .as_ref()
            .and_then(|draft| {
                self.recovered_drafts
                    .iter()
                    .position(|candidate| candidate == draft)
            })
            .map(|index| (index, self.recovered_drafts.remove(index)));
        let previous = match draft {
            Some(draft) => self.drafts.insert(actor.into(), draft),
            None => self.drafts.remove(actor),
        };
        let entry = Entry::Draft {
            actor: actor.to_owned(),
            value: self.drafts.get(actor).cloned(),
            claimed: recovered.as_ref().map(|(index, _)| *index),
        };
        if let Err(error) = self.persist(entry) {
            match previous {
                Some(draft) => {
                    self.drafts.insert(actor.into(), draft);
                }
                None => {
                    self.drafts.remove(actor);
                }
            }
            if let Some((index, draft)) = recovered {
                self.recovered_drafts.insert(index, draft);
            }
            return Err(error);
        }
        self.emit("draft_changed", None, Some(actor), None);
        Ok(())
    }

    fn insert(&mut self, source: String, index: usize) -> Cell {
        let cell = StoredCell::new(source);
        self.revisions.insert(cell.id.clone(), 1);
        let view = self.cell_view(&cell);
        self.notebook.cells.insert(index, cell);
        view
    }

    fn cell_view(&self, cell: &StoredCell) -> Cell {
        let result = self.results.get(&cell.id).copied();
        cell.view(
            self.revisions[&cell.id],
            result,
            result.is_none() && !cell.outputs.is_empty(),
        )
    }

    fn require_cell(&self, id: &str, revision: u64) -> std::result::Result<usize, Fault> {
        let index = self
            .notebook
            .cells
            .iter()
            .position(|cell| cell.id == id)
            .ok_or_else(|| Fault::missing("cell not found"))?;
        let current = self.revisions[id];
        if current != revision {
            return Err(Fault::changed(
                ErrorCause::CellChanged,
                format!("cell revision is {current}, expected {revision}"),
            ));
        }
        Ok(index)
    }

    fn draft_ids(&self) -> Vec<String> {
        let mut drafts: Vec<_> = self
            .drafts
            .values()
            .chain(&self.recovered_drafts)
            .map(|draft| draft.cell.clone().unwrap_or_else(|| "new_cell".into()))
            .collect();
        drafts.sort();
        drafts.dedup();
        drafts
    }

    fn snapshot(&self) -> Snapshot {
        self.state().into_snapshot(
            &self.cursor(),
            self.notebook
                .cells
                .iter()
                .map(|cell| self.cell_view(cell))
                .collect(),
        )
    }

    fn enqueue(
        &mut self,
        cell: Option<String>,
        revision: Option<u64>,
        source: String,
        actor: &str,
    ) -> Run {
        let id = new_id();
        let run = Run {
            id: id.clone(),
            cell,
            revision,
            source,
            actor: actor.into(),
            started: false,
            outcome: None,
            outputs: vec![],
        };
        self.runs.insert(id.clone(), run.clone());
        self.run_actor_kinds
            .insert(id.clone(), self.actor_kind(actor));
        self.order.push(id.clone());
        self.pending.push_back(id.clone());
        self.emit("run_queued", Some(&id), Some(actor), None);
        run
    }

    fn get_run(&self, id: &str) -> std::result::Result<&Run, Fault> {
        self.runs
            .get(id)
            .ok_or_else(|| Fault::missing("run not found"))
    }

    fn cancel(&mut self, id: &str, actor: &str) -> std::result::Result<(), Fault> {
        let position = self
            .pending
            .iter()
            .position(|pending| pending == id)
            .ok_or_else(|| Fault::conflict("run is not waiting"))?;
        self.pending.remove(position);
        self.runs.get_mut(id).expect("pending run exists").outcome = Some(Outcome::Canceled);
        if self
            .pause
            .as_ref()
            .is_some_and(|pause| pause.run == id && pause.reason == PauseReason::SourceChanged)
        {
            self.pause = None;
        }
        self.emit("run_canceled", Some(id), Some(actor), None);
        Ok(())
    }

    fn current_pause(&self) -> Option<Pause> {
        let mut pause = self.pause.clone()?;
        if pause.reason == PauseReason::SourceChanged {
            pause.current_revision = self.runs[&pause.run]
                .cell
                .as_ref()
                .and_then(|cell| self.revisions.get(cell))
                .copied();
        }
        Some(pause)
    }

    fn require_pause(&self, id: &str) -> std::result::Result<Pause, Fault> {
        self.pause
            .clone()
            .filter(|pause| pause.id == id)
            .ok_or_else(|| Fault::conflict("this pause is no longer current"))
    }

    fn resolve(
        &mut self,
        id: &str,
        choice: Resolution,
        revision: Option<u64>,
        actor: &str,
    ) -> std::result::Result<(), Fault> {
        let pause = self.require_pause(id)?;
        if pause.reason != PauseReason::SourceChanged {
            return Err(Fault::conflict("use queue resume for this pause"));
        }
        match choice {
            Resolution::Cancel => return self.cancel(&pause.run, actor),
            Resolution::Submitted => {
                self.approved_source = Some(pause.run.clone());
            }
            Resolution::Current => {
                let run = self.runs.get_mut(&pause.run).expect("paused run");
                let id = run.cell.as_deref().expect("source pause has cell");
                let current = self.revisions.get(id).copied();
                if current.is_none() || current != revision {
                    return Err(Fault::conflict("specify the current cell revision"));
                }
                let cell = self
                    .notebook
                    .cells
                    .iter()
                    .find(|cell| cell.id == id)
                    .expect("revision has cell");
                run.source = cell.source.clone();
                run.revision = current;
            }
        }
        self.pause = None;
        let event = if choice == Resolution::Current {
            "current_source_selected"
        } else {
            "submitted_source_selected"
        };
        self.emit(event, Some(&pause.run), Some(actor), None);
        Ok(())
    }

    fn advance(&mut self) {
        if self.stop || self.active.is_some() || self.pause.is_some() {
            return;
        }
        let Some(id) = self.pending.front().cloned() else {
            return;
        };
        let run = &self.runs[&id];
        if let Some(cell) = &run.cell {
            let current = self.revisions.get(cell).copied();
            if run.revision != current && self.approved_source.as_deref() != Some(&id) {
                self.pause = Some(Pause {
                    id: new_id(),
                    run: id.clone(),
                    reason: PauseReason::SourceChanged,
                    submitted_revision: run.revision,
                    current_revision: current,
                });
                self.emit("queue_paused", Some(&id), None, None);
                return;
            }
        }
        self.approved_source = None;
        self.pending.pop_front();
        self.active = Some(id.clone());
        let start = self
            .persist(Entry::Start { run: id.clone() })
            .and_then(|_| self.start_run(&id));
        match start {
            Ok(()) => {
                self.runs.get_mut(&id).expect("active run").started = true;
                self.execution_count += 1;
                self.emit("run_started", Some(&id), None, None);
            }
            Err(error) => {
                self.add_output(&id, error_output(&format!("{error:#}")));
                self.finish(&id, Outcome::Failed, PauseReason::RunFailed);
            }
        }
    }

    fn start_run(&mut self, id: &str) -> Result<()> {
        if self.worker.is_none() {
            self.worker = Some(Worker::start(
                &self.config.python,
                &self.config.cwd,
                self.worker_events.clone(),
            )?);
        }
        let source = &self.runs[id].source;
        self.worker
            .as_mut()
            .expect("worker exists")
            .execute(id, source)
    }

    fn on_worker(&mut self, event: WorkerEvent) {
        match event {
            WorkerEvent::Output { run, output } if self.active.as_deref() == Some(&run) => {
                self.add_output(&run, output)
            }
            WorkerEvent::Finished { run, outcome } if self.active.as_deref() == Some(&run) => {
                self.finish(&run, outcome, PauseReason::RunFailed)
            }
            WorkerEvent::Disconnected(message) => {
                self.worker = None;
                if let Some(id) = self.active.clone() {
                    self.add_output(&id, error_output(&message));
                    self.unknown_runs.push(id.clone());
                    self.finish(&id, Outcome::Unknown, PauseReason::WorkerLost);
                } else if let Some(id) = self.order.last().cloned() {
                    if self.pause.is_none() {
                        self.pause = Some(Pause {
                            id: new_id(),
                            run: id.clone(),
                            reason: PauseReason::WorkerLost,
                            submitted_revision: None,
                            current_revision: None,
                        });
                    }
                    self.emit("worker_lost", Some(&id), None, Some(error_output(&message)));
                }
            }
            _ => {}
        }
    }

    fn add_output(&mut self, id: &str, output: Output) {
        self.runs
            .get_mut(id)
            .expect("active run")
            .outputs
            .push(output);
        self.emit("run_output", Some(id), None, None);
    }

    fn finish(&mut self, id: &str, outcome: Outcome, reason: PauseReason) {
        let run = self.runs.get_mut(id).expect("active run");
        run.outcome = Some(outcome);
        self.active = None;
        let updated_cell = self
            .notebook
            .cells
            .iter_mut()
            .enumerate()
            .find(|(_, cell)| Some(&cell.id) == run.cell.as_ref());
        let cell_index = updated_cell.map(|(index, cell)| {
            cell.outputs.clone_from(&run.outputs);
            cell.meta
                .insert("exec_count".into(), Value::from(self.execution_count));
            if let Some(revision) = run.revision {
                cell.record_result(
                    revision,
                    &Actor {
                        id: run.actor.clone(),
                        kind: self.run_actor_kinds[id],
                    },
                );
                self.results.insert(cell.id.clone(), revision);
            }
            self.cell_output_generations
                .insert(cell.id.clone(), self.sequence + 1);
            self.revision += 1;
            index
        });
        let result = cell_index.map(|index| {
            let cell = &self.notebook.cells[index];
            CellResult {
                id: cell.id.clone(),
                outputs: cell.outputs.clone(),
                meta: cell.meta.clone(),
            }
        });
        if let Err(error) = self.persist(Entry::Finish {
            result,
            unknown: (outcome == Outcome::Unknown).then(|| id.to_owned()),
        }) {
            self.checkpoint_required = true;
            self.add_output(id, error_output(&format!("recovery: {error:#}")));
        }
        let cell = cell_index.map(|index| self.cell_upsert(index));
        self.record_event("run_finished", Some(id), None, None, cell, None);
        if outcome != Outcome::Succeeded {
            self.pause = Some(Pause {
                id: new_id(),
                run: id.into(),
                reason,
                submitted_revision: None,
                current_revision: None,
            });
            self.emit("queue_paused", Some(id), None, None);
        }
    }

    fn save(&mut self, revision: u64, path: Option<&Path>, actor: &str) -> Response {
        if revision != self.revision {
            return Err(Fault::changed(
                ErrorCause::NotebookChanged,
                format!(
                    "notebook revision is {}, expected {revision}",
                    self.revision
                ),
            ));
        }
        let path = path
            .map(storage::absolute)
            .transpose()?
            .or_else(|| self.config.path.clone())
            .context("specify a notebook path")?;
        let changed_path = self.config.path.as_ref() != Some(&path);
        let destination_recovery = recovery_path(&self.config, Some(&path))?;
        let _registry = changed_path
            .then(|| client::registry_lock(&self.config.root))
            .transpose()?;
        if changed_path && client::lookup(&self.config.root, &path)?.is_some() {
            return Err(Fault::changed(
                ErrorCause::DestinationOpen,
                "destination is already open in another session",
            ));
        }
        if changed_path
            && destination_recovery
                .try_exists()
                .context("inspect destination recovery")?
        {
            return Err(Fault::changed(
                ErrorCause::DestinationRecovery,
                "destination has unsaved recovery work; open it and resolve recovery first",
            ));
        }
        let hash = match fs::read(&path) {
            Ok(bytes) => Some(storage::digest(&bytes)),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(anyhow::Error::from(error).into()),
        };
        if changed_path && hash.is_some() {
            return Err(Fault::changed(
                ErrorCause::DestinationExists,
                "Save As destination already exists",
            ));
        }
        if !changed_path && hash != self.file_hash {
            return Err(Fault::changed(
                ErrorCause::FileChanged,
                "file changed on disk",
            ));
        }
        let mut updated = self.notebook.clone();
        let bytes = storage::notebook_bytes(&mut updated)?;
        let written_hash = storage::digest(&bytes);
        let mut record = self.recovery_record();
        record.path = Some(path.clone());
        record.base_hash = hash;
        record.next_hash = Some(written_hash.clone());
        record.notebook = updated.clone();
        // Commit the private history before making its corresponding notebook bytes visible.
        if !self.edits.records.is_empty() {
            storage::write_json(
                &history::saved_path(&path, &written_hash)?,
                &self.edits.records,
            )?;
        }
        let mut staged = Journal::default();
        staged.checkpoint(
            &destination_recovery,
            record,
            self.drafts.keys().cloned().collect(),
        )?;
        let save_result = (|| {
            if changed_path {
                client::write_binding(&self.config.root, &path, &self.config.id)?;
            }
            storage::write_atomic(&path, &bytes)
        })();
        if let Err(error) = save_result {
            if changed_path {
                let _ = storage::remove(&client::binding(&self.config.root, &path));
                let _ = staged.clear(&destination_recovery);
            } else {
                self.journal = staged;
            }
            return Err(error.into());
        }
        self.journal = staged;
        let old_path = self.config.path.replace(path.clone());
        self.notebook = updated;
        if !changed_path
            && let Some(old) = &self.file_hash
            && old != &written_hash
            && let Ok(previous) = history::saved_path(&path, old)
        {
            let _ = storage::remove(&previous);
        }
        self.file_hash = Some(written_hash);
        self.saved = self.revision;
        if changed_path {
            if let Some(old_path) = old_path {
                let _ = storage::remove(&client::binding(&self.config.root, &old_path));
            }
            let old_recovery = std::mem::replace(&mut self.recovery_path, destination_recovery);
            let _ = storage::remove(&old_recovery);
        }
        if let Err(error) = self.checkpoint() {
            self.checkpoint_required = true;
            self.emit(
                "recovery_error",
                None,
                None,
                Some(error_output(&format!("{error:#}"))),
            );
        }
        let _ = storage::add_recent(&path);
        self.emit("notebook_saved", None, Some(actor), None);
        Ok(Reply::Saved {
            revision,
            path,
            drafts: self.draft_ids(),
        })
    }

    fn recover(&mut self, restore: bool) -> Result<()> {
        let pending = self
            .recovery
            .as_ref()
            .context("no notebook recovery is pending")?;
        if !restore {
            self.journal.clear(&self.recovery_path)?;
            self.recovery = None;
            return Ok(());
        }
        ensure!(
            self.file_hash == pending.base_hash
                || (pending.next_hash.is_some() && self.file_hash == pending.next_hash),
            "saved notebook changed after the recovery copy was written"
        );
        // Transfer live-editor ownership to recovered drafts before accepting another mutation.
        let mut restored = pending.clone();
        restored.unknown_runs.clone_from(&self.unknown_runs);
        restored.active = None;
        restored.next_hash = None;
        restored.base_hash.clone_from(&self.file_hash);
        self.journal
            .checkpoint(&self.recovery_path, restored, Vec::new())?;
        let recovery = self.recovery.take().expect("recovery is pending");
        self.notebook = recovery.notebook;
        self.edits = recovery.edits.into();
        self.revisions = self
            .notebook
            .cells
            .iter()
            .map(|cell| {
                (
                    cell.id.clone(),
                    recovery
                        .revisions
                        .get(&cell.id)
                        .copied()
                        .unwrap_or_else(|| cell.source_revision()),
                )
            })
            .collect();
        self.recovered_drafts = recovery.drafts;
        for draft in &mut self.recovered_drafts {
            if let Some(cell) = self
                .notebook
                .cells
                .iter()
                .find(|cell| Some(&cell.id) == draft.cell.as_ref())
            {
                let current = self.revisions[&cell.id];
                draft.base_revision = Some(if cell.source == draft.base {
                    current
                } else {
                    current.saturating_sub(1)
                });
            }
        }
        self.revision += 1;
        Ok(())
    }

    fn recovery_clean(&self) -> bool {
        self.revision == self.saved
            && self.drafts.is_empty()
            && self.recovered_drafts.is_empty()
            && self.unknown_runs.is_empty()
            && self.active.is_none()
    }

    fn checkpoint(&mut self) -> Result<()> {
        if self.recovery_clean() {
            return self.journal.clear(&self.recovery_path);
        }
        let record = self.recovery_record();
        self.journal.checkpoint(
            &self.recovery_path,
            record,
            self.drafts.keys().cloned().collect(),
        )
    }

    fn persist(&mut self, entry: Entry) -> Result<()> {
        if self.checkpoint_required || self.recovery_clean() || self.journal.compact_due() {
            self.checkpoint()?;
            self.checkpoint_required = false;
            return Ok(());
        }
        self.journal.append(
            &self.recovery_path,
            self.config.path.clone(),
            self.file_hash.clone(),
            entry,
        )
    }

    fn recovery_record(&self) -> Recovery {
        Recovery {
            path: self.config.path.clone(),
            base_hash: self.file_hash.clone(),
            next_hash: None,
            notebook: self.notebook.clone(),
            edits: self.edits.records.clone(),
            revisions: self.revisions.clone(),
            drafts: self
                .drafts
                .values()
                .chain(&self.recovered_drafts)
                .cloned()
                .collect(),
            active: self.active.clone(),
            unknown_runs: self.unknown_runs.clone(),
        }
    }

    fn attach(&mut self, actor: &str, kind: ActorKind) -> std::result::Result<(), Fault> {
        use std::collections::hash_map::Entry;
        if kind == ActorKind::Cli {
            return Err(Fault::invalid("an editor kind is required"));
        }
        let Entry::Vacant(editor) = self.editors.entry(actor.into()) else {
            return Err(Fault::conflict("editor is already attached"));
        };
        editor.insert(kind);
        self.was_attached = true;
        self.emit("editor_attached", None, Some(actor), None);
        Ok(())
    }

    fn detach(&mut self, id: &str) -> bool {
        let Some(kind) = self.editors.remove(id) else {
            return false;
        };
        let actor = Actor {
            id: id.into(),
            kind,
        };
        self.record_event("editor_detached", None, Some(actor), None, None, None);
        true
    }

    fn actor_kind(&self, id: &str) -> ActorKind {
        self.editors.get(id).copied().unwrap_or(ActorKind::Cli)
    }

    fn actor(&self, id: &str) -> Actor {
        Actor {
            id: id.into(),
            kind: self.actor_kind(id),
        }
    }

    fn emit(&mut self, kind: &str, run: Option<&str>, actor: Option<&str>, output: Option<Output>) {
        self.record_event(
            kind,
            run,
            actor.map(|id| self.actor(id)),
            output,
            None,
            None,
        );
    }

    fn record_event(
        &mut self,
        kind: &str,
        run: Option<&str>,
        actor: Option<Actor>,
        output: Option<Output>,
        cell: Option<CellChange>,
        edit: Option<EditRef>,
    ) {
        self.sequence += 1;
        let output_index = (kind == "run_output").then(|| {
            self.runs[run.expect("output event has a run")]
                .outputs
                .len()
                - 1
        });
        let legacy_actor = actor.as_ref().map(|actor| actor.id.clone());
        let actor = actor.or_else(|| {
            run.map(|id| Actor {
                id: self.runs[id].actor.clone(),
                kind: self.run_actor_kinds[id],
            })
        });
        self.events.push_back(LegacyEvent {
            event: Event {
                sequence: self.sequence,
                kind: kind.into(),
                run: run.map(str::to_owned),
                actor: legacy_actor,
                output,
            },
            output_index,
        });
        if self.events.len() > 512 {
            self.events.pop_front();
        }
        let run = run.map(|id| {
            let run = &self.runs[id];
            if output_index.is_some() {
                RunChange::Output {
                    id: id.into(),
                    outputs: Self::run_output_range(run),
                }
            } else {
                RunChange::Upsert {
                    run: self.run_state(run),
                }
            }
        });
        let state = (!matches!(
            kind,
            "run_output" | "interrupt_requested" | "recovery_error"
        ))
        .then(|| self.state());
        self.replay.record(SessionChange {
            edit,
            cursor: self.cursor(),
            kind: kind.into(),
            actor,
            state,
            cell,
            run,
        });
    }

    fn cell_upsert(&self, index: usize) -> CellChange {
        CellChange::Upsert {
            index,
            cell: self.cell_state(&self.notebook.cells[index]),
        }
    }

    fn change(
        &mut self,
        kind: CellMutation,
        actor: &str,
        cell: &str,
        index: usize,
        before: Option<(u64, &str)>,
        edit_key: Option<RequestKey>,
    ) -> Result<()> {
        let kind_of_edit = match kind {
            CellMutation::Add | CellMutation::KeepScratch => EditKind::Add,
            CellMutation::Edit => EditKind::Edit,
            CellMutation::Delete => EditKind::Delete,
        };
        let reference = EditRef {
            id: new_id(),
            kind: kind_of_edit,
            actor: self.actor(actor),
            cell: cell.into(),
            before_revision: before.map(|(rev, _)| rev),
            after_revision: self.revisions.get(cell).copied(),
        };
        let entry = JournalEdit {
            change: reference.clone(),
            request: edit_key,
        };
        let after = reference
            .after_revision
            .map(|_| self.notebook.cells[index].source.as_str());
        self.edits.push(
            entry
                .clone()
                .with_sources(before.map(|(_, source)| source), after),
        );
        let history = Some(entry);
        self.revision += 1;
        let entry = match kind {
            CellMutation::Delete => Entry::Delete {
                history,
                id: cell.to_owned(),
            },
            CellMutation::Edit => Entry::Edit {
                history,
                id: cell.to_owned(),
                source: self.notebook.cells[index].source.clone(),
                revision: self.revisions[cell],
            },
            CellMutation::Add | CellMutation::KeepScratch => Entry::Insert {
                history,
                index,
                cell: self.notebook.cells[index].clone(),
            },
        };
        if let Err(error) = self.persist(entry) {
            self.edits.rollback();
            self.revision -= 1;
            return Err(error);
        }
        let change = match kind {
            CellMutation::Delete => {
                self.cell_output_generations.remove(cell);
                CellChange::Delete { id: cell.into() }
            }
            CellMutation::KeepScratch => {
                self.results.insert(cell.into(), self.revisions[cell]);
                self.cell_output_generations
                    .insert(cell.into(), self.sequence + 1);
                self.cell_upsert(index)
            }
            CellMutation::Add | CellMutation::Edit => self.cell_upsert(index),
        };
        self.record_event(
            kind.event(),
            None,
            Some(self.actor(actor)),
            None,
            Some(change),
            Some(reference),
        );
        Ok(())
    }
}

fn error_output(message: &str) -> Output {
    Output {
        kind: "error".into(),
        text: Some(message.into()),
        ..Default::default()
    }
}

pub(crate) fn verify(path: &Path, python: Option<&Path>) -> Result<Value> {
    let path = storage::absolute(path)?;
    let (notebook, hash) = storage::read_notebook(&path)?;
    let cwd = path.parent().context("notebook needs a directory")?;
    let python = client::resolve_python(python, cwd)?;
    let (sender, receiver) = mpsc::channel();
    let mut worker = Worker::start(&python, cwd, sender)?;
    let mut outcomes = Vec::new();
    let mut passed = true;
    for cell in notebook.cells {
        let id = new_id();
        worker.execute(&id, &cell.source)?;
        let mut outputs = Vec::new();
        let outcome = loop {
            match receiver.recv().context("verification worker ended")? {
                WorkerEvent::Output { run, output } if run == id => outputs.push(output),
                WorkerEvent::Finished { run, outcome } if run == id => break outcome,
                WorkerEvent::Disconnected(message) => {
                    outputs.push(error_output(&message));
                    break Outcome::Unknown;
                }
                _ => continue,
            }
        };
        outcomes.push(
            serde_json::json!({"cell": cell.id, "run": id, "outcome": outcome, "outputs": outputs}),
        );
        if outcome != Outcome::Succeeded {
            passed = false;
            break;
        }
    }
    ensure!(!hash.is_empty(), "missing notebook revision digest");
    Ok(
        serde_json::json!({"path": path, "sha256": hash, "python": python, "passed": passed, "cells": outcomes}),
    )
}
