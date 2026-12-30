use crate::{
    client::{self, Config},
    history::{self, History, JournalEdit, RequestKey},
    journal::{self, CellResult, Entry, Journal},
    protocol::*,
    storage::{self, Notebook, Recovery, StoredCell},
    worker::{NotebookRuntime, Worker, WorkerEvent},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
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

mod blocks;
mod branches;
use blocks::{StructureAction, UndoGuard};
mod executions;
mod experiments;
mod reviews;
mod stream;
use reviews::AgentState;

const MAX_COMPLETED_RUNS: usize = 512;
const MAX_COMPLETED_RUN_BYTES: usize = 64 * 1024 * 1024;
const MAX_REQUEST_KEYS: usize = 2048;
const MAX_STRUCTURE_UNDO: usize = 50;
// Loading the child and saving a marked run both wait for checkpoint I/O.
const CHECKPOINT_TIMEOUT: Duration = Duration::from_secs(360);
const WORKER_RPC_TIMEOUT: Duration = Duration::from_secs(3);
const SCHEMA_RPC_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
struct StructureSnapshot {
    content_bytes: usize,
    worker_generation: u64,
    undo: Option<UndoGuard>,
    cells: Vec<StoredCell>,
    revisions: HashMap<String, u64>,
    results: HashMap<String, u64>,
    kept: HashMap<String, String>,
}

#[derive(Clone, PartialEq, Eq)]
struct SqlRunSpec {
    connection: Option<String>,
    into: Option<String>,
}

impl SqlRunSpec {
    fn from_cell(cell: &StoredCell) -> Option<Self> {
        (cell.kind == CellKind::Sql).then(|| Self {
            connection: cell.sql_connection(),
            into: cell.sql_into(),
        })
    }
}

enum WorkerRpcKind {
    Exploration { creation: Option<String> },
    Variables,
    Complete,
    IntrospectSchema { connection: String },
    CheckpointCapture(Box<branches::PendingCapture>),
    CheckpointDownload { checkpoint_id: String },
    CheckpointDelete { checkpoint_id: String },
}

enum AsyncResult {
    DrivePull {
        actor: String,
        path: PathBuf,
        discard_local: bool,
        expected_revision: u64,
        expected_file_hash: Option<String>,
        result: Result<crate::drive::StagedDrivePull>,
        respond: SyncSender<Reply>,
    },
    DrivePush {
        actor: String,
        result: Result<crate::drive::DriveSyncOutcome>,
        respond: SyncSender<Reply>,
    },
    BackendSwitched {
        actor: String,
        result: Result<(crate::colab::KernelBackend, Worker, Receiver<WorkerEvent>)>,
        respond: SyncSender<Reply>,
    },
    ColabCheckpointDeleteProbe {
        checkpoint_id: String,
        runtime_name: String,
        result: Result<crate::colab::ColabRuntime>,
        respond: SyncSender<Reply>,
    },
}

enum DeferredWorkerRpc {
    Fallthrough,
    Immediate(Box<Reply>),
    Pending {
        request_id: String,
        kind: WorkerRpcKind,
        timeout: Duration,
    },
}

struct PendingWorkerRpc {
    kind: WorkerRpcKind,
    recipient: WorkerRpcRecipient,
    deadline: Instant,
}

enum WorkerRpcRecipient {
    Client(SyncSender<Reply>),
    Review(String),
}

struct BoundedMap<V> {
    order: VecDeque<String>,
    values: HashMap<String, V>,
    limit: usize,
}

impl<V> BoundedMap<V> {
    fn new(limit: usize) -> Self {
        Self {
            order: VecDeque::new(),
            values: HashMap::new(),
            limit,
        }
    }

    fn get(&self, key: &str) -> Option<&V> {
        self.values.get(key)
    }

    fn contains_key(&self, key: &str) -> bool {
        self.values.contains_key(key)
    }

    fn insert(&mut self, key: String, value: V) {
        if !self.values.contains_key(&key) {
            self.order.push_back(key.clone());
        }
        self.values.insert(key, value);
        while self.values.len() > self.limit {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.values.remove(&oldest);
        }
    }

    fn retain(&mut self, mut keep: impl FnMut(&str, &V) -> bool) {
        self.values.retain(|key, value| keep(key, value));
        self.order.retain(|key| self.values.contains_key(key));
    }
}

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

#[derive(Debug)]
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
    Worker(u64, WorkerEvent),
    Async(Box<AsyncResult>),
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
    branch: branches::Branch,
    config: Config,
    analytics: Option<crate::analytics::Session>,
    python_verified: bool,
    notebook: Notebook,
    edits: History,
    unchanged_edits: BoundedMap<(String, Reply)>,
    revisions: HashMap<String, u64>,
    results: HashMap<String, u64>,
    cell_output_generations: HashMap<String, u64>,
    loaded_output_generation: u64,
    revision: u64,
    saved: u64,
    execution_count: usize,
    file_hash: Option<String>,
    worker: Option<Worker>,
    worker_generation: u64,
    commands: Sender<Message>,
    active: Option<String>,
    active_execution: Option<executions::Receipt>,
    active_experiment: Option<experiments::NotebookIdentity>,
    runs: HashMap<String, Run>,
    run_actor_kinds: HashMap<String, ActorKind>,
    run_started_at: HashMap<String, Instant>,
    run_sql: HashMap<String, SqlRunSpec>,
    order: Vec<String>,
    pending: VecDeque<String>,
    pause: Option<Pause>,
    requests: BoundedMap<(Request, String)>,
    batch_requests: BoundedMap<(Request, Vec<String>)>,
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
    undo_stack: VecDeque<StructureSnapshot>,
    redo_stack: VecDeque<StructureSnapshot>,
    stdin_prompt: Option<StdinPrompt>,
    kernel_pid: Option<u32>,
    kernel_rss_bytes: Option<u64>,
    python_version: Option<String>,
    vars_generation: u64,
    backend: crate::colab::KernelBackend,
    pending_colab_restart: bool,
    drive: Option<crate::drive::DriveSyncMeta>,
    pending_worker_rpcs: HashMap<String, PendingWorkerRpc>,
    checkpoint_probe_in_flight: bool,
    switch_backend_in_flight: bool,
    drive_sync_in_flight: bool,
    guided: AgentState,
    #[cfg(test)]
    schema_cache_dir: Option<PathBuf>,
    #[cfg(test)]
    connections_path: Option<PathBuf>,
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
    let mut session = match Session::load(config, sender) {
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
    if !session.branch.child() {
        session.analytics = crate::analytics::Session::start();
    }
    session.run(commands);
    let registry = client::registry_lock(&session.config.root)?;
    if let Some(path) = &session.config.path {
        let binding = client::binding(&session.config.root, path);
        if storage::read_optional::<String>(&binding)?.as_deref() == Some(&session.config.id) {
            storage::remove(&binding)?;
        }
    }
    drop(registry);
    if let Some(analytics) = session.analytics.take() {
        analytics.flush();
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
    let timeout = match match &request.request {
        Request::AtNotebook { request, .. } => request.as_ref(),
        request => request,
    } {
        Request::SwitchBackend {
            target: crate::colab::KernelTarget::ColabNew { .. },
        } => Duration::from_secs(150),
        Request::SwitchBackend { .. }
        | Request::ColabUpload { .. }
        | Request::ColabDownload { .. }
        | Request::DriveSync { .. } => Duration::from_secs(130),
        Request::Ping
        | Request::Branch { .. }
        | Request::Variables
        | Request::ResolveReview { .. } => CHECKPOINT_TIMEOUT,
        Request::Explore { .. } => reviews::EXPLORE_REQUEST_TIMEOUT,
        // Colab may still be returning the kernel ID needed for worker shutdown.
        Request::Stop { .. }
        | Request::StopForBranchDeletion { .. }
        | Request::RestartKernel { .. }
        | Request::RestartAndRunAll => Duration::from_secs(50),
        _ => Duration::from_secs(20),
    };
    let (respond, reply) = mpsc::sync_channel(1);
    let (signal, sent) = mpsc::channel();
    incoming
        .send(Message::Request(request, respond, sent))
        .map_err(|_| anyhow::anyhow!("session is closed"))?;
    let reply = reply.recv_timeout(timeout)?;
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
    fn load(config: Config, commands: Sender<Message>) -> Result<Self> {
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
        let branch = branches::Branch::load(&config, &notebook, &revisions, recovery.is_some())?;
        let mut unknown_runs = recovery
            .as_ref()
            .map(|entry| entry.unknown_runs.clone())
            .unwrap_or_default();
        if let Some(run) = recovery.as_ref().and_then(|entry| entry.active.clone())
            && !unknown_runs.contains(&run)
        {
            unknown_runs.push(run);
        }
        if !branch.child()
            && file_hash.is_some()
            && let Some(path) = &config.path
        {
            let _ = storage::add_recent(path);
        }
        let drive = config
            .path
            .as_deref()
            .and_then(|path| crate::drive::status_for_path(path, false));
        Ok(Self {
            config,
            analytics: None,
            python_verified: false,
            notebook,
            edits: edits.into(),
            unchanged_edits: BoundedMap::new(MAX_REQUEST_KEYS),
            revisions,
            results: HashMap::new(),
            cell_output_generations: HashMap::new(),
            loaded_output_generation: 0,
            revision: 1,
            saved: 1,
            execution_count: 0,
            file_hash,
            worker: None,
            worker_generation: 0,
            commands,
            active: None,
            active_execution: None,
            active_experiment: None,
            runs: HashMap::new(),
            run_actor_kinds: HashMap::new(),
            run_started_at: HashMap::new(),
            run_sql: HashMap::new(),
            order: vec![],
            pending: VecDeque::new(),
            pause: None,
            requests: BoundedMap::new(MAX_REQUEST_KEYS),
            batch_requests: BoundedMap::new(MAX_REQUEST_KEYS),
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
            undo_stack: VecDeque::new(),
            redo_stack: VecDeque::new(),
            stdin_prompt: None,
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            backend: branch.backend.clone(),
            branch,
            pending_colab_restart: false,
            drive,
            pending_worker_rpcs: HashMap::new(),
            checkpoint_probe_in_flight: false,
            switch_backend_in_flight: false,
            drive_sync_in_flight: false,
            guided: AgentState::default(),
            #[cfg(test)]
            schema_cache_dir: None,
            #[cfg(test)]
            connections_path: None,
            stop: false,
            discard: false,
        })
    }

    fn run(&mut self, commands: Receiver<Message>) {
        let attach_deadline = Instant::now() + Duration::from_secs(20);
        while !self.stop {
            let mut next_deadline = (self.config.lifetime == Lifetime::Editor
                && !self.was_attached)
                .then_some(attach_deadline);
            for pending in self.pending_worker_rpcs.values() {
                next_deadline = Some(match next_deadline {
                    Some(current) => current.min(pending.deadline),
                    None => pending.deadline,
                });
            }
            if self.branch.waiting {
                let retry = Instant::now() + Duration::from_millis(50);
                next_deadline = Some(next_deadline.map_or(retry, |d| d.min(retry)));
            }
            let next = match next_deadline {
                Some(deadline) => {
                    commands.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                }
                None => commands
                    .recv()
                    .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            };
            match next {
                Ok(Message::Request(request, response, sent)) => {
                    self.handle_request_message(request, response, sent);
                    self.advance();
                }
                Ok(Message::Worker(generation, event)) => {
                    self.on_worker(generation, event);
                    self.advance();
                }
                Ok(Message::Async(result)) => {
                    self.on_async(*result);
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
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    self.expire_worker_rpcs();
                    if self.branch.waiting {
                        self.advance();
                    }
                    if self.config.lifetime == Lifetime::Editor
                        && !self.was_attached
                        && Instant::now() >= attach_deadline
                    {
                        self.stop = true;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            self.publish_branch_changes();
            self.expire_worker_rpcs();
        }
        self.shutdown();
    }

    fn handle_request_message(
        &mut self,
        request: Envelope,
        response: SyncSender<Reply>,
        sent: Receiver<()>,
    ) {
        if request.version != 1 || request.actor.len() > 256 {
            let _ = response.send(Reply::Error {
                cause: None,
                code: "invalid".into(),
                message: "unsupported protocol or actor".into(),
            });
            return;
        }
        if let Some(deferred) = self.try_defer_worker_rpc(&request.request, &request.actor) {
            match deferred {
                Ok(DeferredWorkerRpc::Immediate(reply)) => {
                    let _ = response.send(*reply);
                    return;
                }
                Ok(DeferredWorkerRpc::Pending {
                    request_id,
                    kind,
                    timeout,
                }) => {
                    self.pending_worker_rpcs.insert(
                        request_id,
                        PendingWorkerRpc {
                            kind,
                            recipient: WorkerRpcRecipient::Client(response),
                            deadline: Instant::now() + timeout,
                        },
                    );
                    return;
                }
                Ok(DeferredWorkerRpc::Fallthrough) => {}
                Err(fault) => {
                    let _ = response.send(Reply::Error {
                        cause: fault.cause,
                        code: fault.code.into(),
                        message: fault.message,
                    });
                    return;
                }
            }
        }
        let Some(response) =
            self.try_defer_async_request(&request.request, &request.actor, response)
        else {
            return;
        };
        let reply = self.request(request.request, &request.actor);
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
    }

    fn list_sql_connections(&self) -> Result<Vec<crate::connections::ConnectionConfig>> {
        #[cfg(test)]
        if let Some(path) = self.connections_path.as_deref() {
            let configured = crate::connections::load_connections(Some(path))?;
            let has_local = configured.iter().any(|conn| conn.name == "local");
            let mut all = Vec::with_capacity(configured.len() + usize::from(!has_local));
            if !has_local {
                all.push(crate::connections::default_local_connection());
            }
            all.extend(configured);
            return Ok(all);
        }
        crate::connections::list_effective_connections()
    }

    fn resolve_sql_connection(
        &self,
        name: Option<&str>,
    ) -> Result<crate::connections::ConnectionConfig> {
        #[cfg(test)]
        if let Some(path) = self.connections_path.as_deref() {
            let target = name
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("local");
            let configured = crate::connections::load_connections(Some(path))?;
            if let Some(found) = configured.into_iter().find(|conn| conn.name == target) {
                return Ok(found);
            }
            if target == "local" {
                return Ok(crate::connections::default_local_connection());
            }
            anyhow::bail!(
                "unknown SQL connection '{target}' (configure it in connections.toml or use 'local')"
            );
        }
        crate::connections::resolve_connection_config(name)
    }

    fn load_schema_cache(
        &self,
        connection: &str,
    ) -> Result<Option<crate::connections::SchemaCache>> {
        if self.branch.child() || self.backend != crate::colab::KernelBackend::Local {
            return Ok(None);
        }
        #[cfg(test)]
        if let Some(dir) = self.schema_cache_dir.as_deref() {
            let path = crate::connections::SchemaCache::cache_path_in(dir, connection);
            return crate::connections::SchemaCache::load_from(&path);
        }
        crate::connections::SchemaCache::load(connection)
    }

    fn save_schema_cache(&self, cache: &crate::connections::SchemaCache) {
        if self.branch.child() || self.backend != crate::colab::KernelBackend::Local {
            return;
        }
        #[cfg(test)]
        if let Some(dir) = self.schema_cache_dir.as_deref() {
            let path = crate::connections::SchemaCache::cache_path_in(dir, &cache.connection);
            let _ = cache.save_to(&path);
            return;
        }
        let _ = cache.save();
    }

    fn try_defer_worker_rpc(
        &mut self,
        request: &Request,
        actor: &str,
    ) -> Option<std::result::Result<DeferredWorkerRpc, Fault>> {
        let inner = match request {
            Request::AtNotebook {
                path,
                expected_session,
                request,
            } => {
                if !matches!(
                    **request,
                    Request::Variables
                        | Request::Explore { .. }
                        | Request::Complete { .. }
                        | Request::IntrospectSchema { .. }
                ) {
                    return None;
                }
                if self.config.path.as_ref() != Some(path) {
                    return Some(Err(Fault::conflict(
                        "session no longer owns the requested notebook",
                    )));
                }
                if expected_session
                    .as_ref()
                    .is_some_and(|id| id != &self.config.id)
                {
                    return Some(Err(Fault::conflict(
                        "inline scope belongs to an earlier notebook session",
                    )));
                }
                request.as_ref()
            }
            Request::Explore { .. }
            | Request::Variables
            | Request::Complete { .. }
            | Request::IntrospectSchema { .. } => request,
            _ => return None,
        };
        match inner {
            Request::Explore { action } => Some(self.explore(action, actor)),
            Request::Variables => {
                if self.branch.child()
                    && let Err(error) = self.ensure_worker()
                {
                    self.branch.report(&error);
                    return Some(Err(error.into()));
                }
                let Some(worker) = self.worker.as_ref().filter(|w| w.info().extended) else {
                    return Some(Ok(DeferredWorkerRpc::Fallthrough));
                };
                let req_id = new_id();
                if worker.inspect_vars(&req_id).is_err() {
                    return Some(Ok(DeferredWorkerRpc::Fallthrough));
                }
                Some(Ok(DeferredWorkerRpc::Pending {
                    request_id: req_id,
                    kind: WorkerRpcKind::Variables,
                    timeout: WORKER_RPC_TIMEOUT,
                }))
            }
            Request::Complete {
                cell,
                line,
                col,
                source,
            } => {
                let Some(found) = self.notebook.cells.iter().find(|entry| &entry.id == cell) else {
                    return Some(Err(Fault::missing("cell not found")));
                };
                let code = source.as_deref().unwrap_or(&found.source).to_owned();
                let Some(worker) = self.worker.as_ref().filter(|w| w.info().extended) else {
                    return Some(Ok(DeferredWorkerRpc::Fallthrough));
                };
                let req_id = new_id();
                if worker.complete(&req_id, &code, *line, *col).is_err() {
                    return Some(Ok(DeferredWorkerRpc::Fallthrough));
                }
                Some(Ok(DeferredWorkerRpc::Pending {
                    request_id: req_id,
                    kind: WorkerRpcKind::Complete,
                    timeout: WORKER_RPC_TIMEOUT,
                }))
            }
            Request::IntrospectSchema {
                connection,
                refresh,
            } => {
                let config = match self.resolve_sql_connection(Some(connection)) {
                    Ok(config) => config,
                    Err(err) => return Some(Err(Fault::missing(format!("{err:#}")))),
                };
                if !refresh && let Ok(Some(cached)) = self.load_schema_cache(&config.name) {
                    return Some(Ok(DeferredWorkerRpc::Immediate(Box::new(Reply::Schema(
                        cached,
                    )))));
                }
                let spec = match config.worker_spec(self.backend.is_colab()) {
                    Ok(spec) => spec,
                    Err(err) => return Some(Err(Fault::invalid(format!("{err:#}")))),
                };
                if let Err(err) = self.ensure_worker() {
                    return Some(Err(Fault::invalid(format!("{err:#}"))));
                }
                let Some(worker) = self.worker.as_ref().filter(|w| w.info().extended) else {
                    return Some(Err(Fault::invalid(
                        "schema introspection requires an updated Python worker runtime",
                    )));
                };
                let req_id = new_id();
                if let Err(err) = worker.introspect_schema(&req_id, Some(&spec)) {
                    return Some(Err(Fault::invalid(format!("{err:#}"))));
                }
                Some(Ok(DeferredWorkerRpc::Pending {
                    request_id: req_id,
                    kind: WorkerRpcKind::IntrospectSchema {
                        connection: config.name,
                    },
                    timeout: SCHEMA_RPC_TIMEOUT,
                }))
            }
            _ => None,
        }
    }

    fn expire_worker_rpcs(&mut self) {
        if self.pending_worker_rpcs.is_empty() {
            return;
        }
        let now = Instant::now();
        let expired: Vec<String> = self
            .pending_worker_rpcs
            .iter()
            .filter(|(_, pending)| now >= pending.deadline)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            if let Some(pending) = self.pending_worker_rpcs.remove(&id) {
                self.send_empty_worker_rpc(pending);
            }
        }
    }

    fn fail_pending_worker_rpcs(&mut self) {
        for pending in std::mem::take(&mut self.pending_worker_rpcs).into_values() {
            self.send_empty_worker_rpc(pending);
        }
    }

    fn has_checkpoint_in_flight(&self) -> bool {
        self.checkpoint_probe_in_flight
            || self.pending_worker_rpcs.values().any(|rpc| {
                matches!(
                    rpc.kind,
                    WorkerRpcKind::CheckpointCapture(_)
                        | WorkerRpcKind::CheckpointDownload { .. }
                        | WorkerRpcKind::CheckpointDelete { .. }
                )
            })
    }

    fn try_defer_async_request(
        &mut self,
        request: &Request,
        actor: &str,
        response: SyncSender<Reply>,
    ) -> Option<SyncSender<Reply>> {
        let inner = match request {
            Request::AtNotebook {
                path,
                expected_session,
                request,
            } => {
                if !matches!(
                    **request,
                    Request::ColabUpload { .. }
                        | Request::ColabDownload { .. }
                        | Request::DriveSync { .. }
                        | Request::SwitchBackend { .. }
                        | Request::Branch { .. }
                ) {
                    return Some(response);
                }
                if self.config.path.as_ref() != Some(path) {
                    let _ = response.send(Reply::Error {
                        cause: None,
                        code: "conflict".into(),
                        message: "session no longer owns the requested notebook".into(),
                    });
                    return None;
                }
                if expected_session
                    .as_ref()
                    .is_some_and(|id| id != &self.config.id)
                {
                    let _ = response.send(Reply::Error {
                        cause: None,
                        code: "conflict".into(),
                        message: "inline scope belongs to an earlier notebook session".into(),
                    });
                    return None;
                }
                request.as_ref()
            }
            Request::ColabUpload { .. }
            | Request::ColabDownload { .. }
            | Request::DriveSync { .. }
            | Request::SwitchBackend { .. }
            | Request::Branch { .. }
            | Request::ResolveReview { .. } => request,
            _ => return Some(response),
        };

        let send_fault = |response: SyncSender<Reply>, fault: Fault| {
            let _ = response.send(Reply::Error {
                cause: fault.cause,
                code: fault.code.into(),
                message: fault.message,
            });
        };

        match inner {
            Request::ColabUpload {
                local_path,
                remote_path,
            } => {
                let Some(runtime_name) = self.backend.runtime_name().map(str::to_owned) else {
                    send_fault(
                        response,
                        Fault::conflict("session is not attached to a Google Colab runtime"),
                    );
                    return None;
                };
                let py_hint = (!self.config.python.as_os_str().is_empty())
                    .then_some(self.config.python.clone());
                let local_path = local_path.clone();
                let remote_path = remote_path.clone();
                thread::spawn(move || {
                    let reply = match crate::colab::upload_file(
                        py_hint.as_deref(),
                        &runtime_name,
                        &local_path,
                        &remote_path,
                    ) {
                        Ok(report) => Reply::ColabTransfer(report),
                        Err(error) => {
                            let fault = Fault::from(error);
                            Reply::Error {
                                cause: fault.cause,
                                code: fault.code.into(),
                                message: fault.message,
                            }
                        }
                    };
                    let _ = response.send(reply);
                });
                None
            }
            Request::ColabDownload {
                remote_path,
                local_path,
            } => {
                let Some(runtime_name) = self.backend.runtime_name().map(str::to_owned) else {
                    send_fault(
                        response,
                        Fault::conflict("session is not attached to a Google Colab runtime"),
                    );
                    return None;
                };
                let py_hint = (!self.config.python.as_os_str().is_empty())
                    .then_some(self.config.python.clone());
                let remote_path = remote_path.clone();
                let local_path = local_path.clone();
                thread::spawn(move || {
                    let reply = match crate::colab::download_file(
                        py_hint.as_deref(),
                        &runtime_name,
                        &remote_path,
                        &local_path,
                    ) {
                        Ok(report) => Reply::ColabTransfer(report),
                        Err(error) => {
                            let fault = Fault::from(error);
                            Reply::Error {
                                cause: fault.cause,
                                code: fault.code.into(),
                                message: fault.message,
                            }
                        }
                    };
                    let _ = response.send(reply);
                });
                None
            }
            Request::DriveSync {
                force,
                pull,
                discard_local,
            } => {
                if self.recovery.is_some() {
                    send_fault(
                        response,
                        Fault::conflict("resolve pending notebook recovery before making changes"),
                    );
                    return None;
                }
                if let Err(fault) = self.guard_inherited(inner) {
                    send_fault(response, fault);
                    return None;
                }
                if self.drive_sync_in_flight
                    || self.switch_backend_in_flight
                    || self.has_checkpoint_in_flight()
                {
                    send_fault(
                        response,
                        Fault::conflict(
                            "wait for the in-flight sync, backend switch, or checkpoint operation to finish",
                        ),
                    );
                    return None;
                }
                let Some(path) = self.config.path.clone() else {
                    send_fault(
                        response,
                        Fault::conflict("save the notebook before syncing with Google Drive"),
                    );
                    return None;
                };
                let py_hint = (!self.config.python.as_os_str().is_empty())
                    .then_some(self.config.python.clone());
                let commands = self.commands.clone();
                let actor_owned = actor.to_owned();
                if *pull {
                    let discard_local = *discard_local;
                    if let Err(fault) = self.ensure_drive_pull_safe(&path, discard_local) {
                        send_fault(response, fault);
                        return None;
                    }
                    let expected_revision = self.revision;
                    let expected_file_hash = self.file_hash.clone();
                    self.drive_sync_in_flight = true;
                    thread::spawn(move || {
                        let result = crate::drive::stage_drive_pull(
                            py_hint.as_deref(),
                            &path,
                            discard_local,
                        );
                        let _ = commands.send(Message::Async(Box::new(AsyncResult::DrivePull {
                            actor: actor_owned,
                            path,
                            discard_local,
                            expected_revision,
                            expected_file_hash,
                            result,
                            respond: response,
                        })));
                    });
                } else {
                    if self.revision != self.saved
                        && let Err(fault) = self.save(self.revision, None, false, false, actor)
                    {
                        send_fault(response, fault);
                        return None;
                    }
                    let force = *force;
                    self.drive_sync_in_flight = true;
                    thread::spawn(move || {
                        let result =
                            crate::drive::sync_notebook(py_hint.as_deref(), &path, force, false);
                        let _ = commands.send(Message::Async(Box::new(AsyncResult::DrivePush {
                            actor: actor_owned,
                            result,
                            respond: response,
                        })));
                    });
                }
                None
            }
            Request::SwitchBackend { target } => {
                if matches!(target, crate::colab::KernelTarget::Local { .. }) {
                    return Some(response);
                }
                if self.recovery.is_some() {
                    send_fault(
                        response,
                        Fault::conflict("resolve pending notebook recovery before making changes"),
                    );
                    return None;
                }
                if let Err(fault) = self.guard_inherited(inner) {
                    send_fault(response, fault);
                    return None;
                }
                if self.switch_backend_in_flight
                    || self.has_checkpoint_in_flight()
                    || self.drive_sync_in_flight
                {
                    send_fault(
                        response,
                        Fault::conflict(
                            "wait for the in-flight backend switch, sync, or checkpoint operation to finish",
                        ),
                    );
                    return None;
                }
                if let Err(error) = self.ensure_python_verified() {
                    send_fault(response, error.into());
                    return None;
                }
                let python = self.config.python.clone();
                let cwd = self.config.cwd.clone();
                let child = self.branch.child();
                let current_runtime = self.backend.runtime_name().map(str::to_owned);
                let target = target.clone();
                let commands = self.commands.clone();
                let actor_owned = actor.to_owned();
                self.switch_backend_in_flight = true;
                thread::spawn(move || {
                    let result = (|| -> Result<(
                        crate::colab::KernelBackend,
                        Worker,
                        Receiver<WorkerEvent>,
                    )> {
                        let py_hint = (!python.as_os_str().is_empty()).then_some(python.as_path());
                        let mut allocation = None;
                        let next_backend = match target {
                            crate::colab::KernelTarget::Sandbox => {
                                crate::colab::KernelBackend::Sandbox
                            }
                            crate::colab::KernelTarget::ColabExisting { runtime_name } => {
                                let rt = crate::colab::get_runtime(py_hint, &runtime_name)?;
                                rt.to_backend()
                            }
                            crate::colab::KernelTarget::ColabNew {
                                variant,
                                accelerator,
                                shape,
                            } => {
                                let spec = crate::colab::ColabRuntimeSpec {
                                    variant,
                                    accelerator,
                                    shape,
                                };
                                let (rt, requested) = crate::colab::allocate_runtime(
                                    py_hint,
                                    &spec,
                                    current_runtime.as_deref(),
                                )?;
                                allocation = Some(requested);
                                rt.to_backend()
                            }
                            crate::colab::KernelTarget::Local { .. } => unreachable!(),
                        };
                        let (tx, rx) = mpsc::channel();
                        let worker = Worker::launch(
                            &python,
                            &cwd,
                            &next_backend,
                            false,
                            child,
                            tx,
                        )
                        .map_err(|error| {
                            if let Some(allocation) = allocation {
                                allocation.startup_failed(py_hint, error)
                            } else {
                                error
                            }
                        })?;
                        Ok((next_backend, worker, rx))
                    })();
                    let _ = commands.send(Message::Async(Box::new(AsyncResult::BackendSwitched {
                        actor: actor_owned,
                        result,
                        respond: response,
                    })));
                });
                None
            }
            Request::Branch { action } => match self.start_deferred_branch_op(action, actor) {
                Ok(None) => Some(response),
                Ok(Some(branches::DeferredBranchOp::Immediate(reply))) => {
                    let _ = response.send(*reply);
                    None
                }
                Ok(Some(branches::DeferredBranchOp::WorkerRpc {
                    request_id,
                    kind,
                    timeout,
                })) => {
                    self.pending_worker_rpcs.insert(
                        request_id,
                        PendingWorkerRpc {
                            kind,
                            recipient: WorkerRpcRecipient::Client(response),
                            deadline: Instant::now() + timeout,
                        },
                    );
                    None
                }
                Ok(Some(branches::DeferredBranchOp::SpawnColabDeleteProbe {
                    checkpoint_id,
                    runtime_name,
                    py_hint,
                })) => {
                    self.checkpoint_probe_in_flight = true;
                    let commands = self.commands.clone();
                    thread::spawn(move || {
                        let result = crate::colab::get_runtime(py_hint.as_deref(), &runtime_name);
                        let _ = commands.send(Message::Async(Box::new(
                            AsyncResult::ColabCheckpointDeleteProbe {
                                checkpoint_id,
                                runtime_name,
                                result,
                                respond: response,
                            },
                        )));
                    });
                    None
                }
                Err(fault) => {
                    send_fault(response, fault);
                    None
                }
            },
            Request::ResolveReview { id, decision } => {
                match self.try_defer_resolve_review(id, *decision, actor) {
                    Ok(None) => Some(response),
                    Ok(Some(branches::DeferredBranchOp::WorkerRpc {
                        request_id,
                        kind,
                        timeout,
                    })) => {
                        self.pending_worker_rpcs.insert(
                            request_id,
                            PendingWorkerRpc {
                                kind,
                                recipient: WorkerRpcRecipient::Client(response),
                                deadline: Instant::now() + timeout,
                            },
                        );
                        None
                    }
                    Ok(Some(branches::DeferredBranchOp::Immediate(reply))) => {
                        let _ = response.send(*reply);
                        None
                    }
                    Ok(Some(branches::DeferredBranchOp::SpawnColabDeleteProbe { .. })) => {
                        Some(response)
                    }
                    Err(fault) => {
                        send_fault(response, fault);
                        None
                    }
                }
            }
            _ => Some(response),
        }
    }

    fn on_async(&mut self, result: AsyncResult) {
        match result {
            AsyncResult::DrivePull {
                actor,
                path,
                discard_local,
                expected_revision,
                expected_file_hash,
                result,
                respond,
            } => {
                self.drive_sync_in_flight = false;
                let reply = (|| -> Response {
                    let staged = result?;
                    if self.stop {
                        return Err(Fault::conflict("session is closing"));
                    }
                    if self.recovery.is_some() {
                        return Err(Fault::conflict(
                            "resolve pending notebook recovery before making changes",
                        ));
                    }
                    if self.config.path.as_ref() != Some(&path)
                        || self.revision != expected_revision
                        || self.file_hash != expected_file_hash
                    {
                        return Err(Fault::conflict(
                            "notebook changed while pulling from Google Drive; pull cancelled without overwriting local changes",
                        ));
                    }
                    self.ensure_drive_pull_safe(&path, discard_local)?;
                    let outcome = crate::drive::commit_drive_pull(staged, discard_local)?;
                    self.reload_after_drive_pull(&path, outcome, &actor)
                })()
                .unwrap_or_else(|fault| Reply::Error {
                    cause: fault.cause,
                    code: fault.code.into(),
                    message: fault.message,
                });
                let _ = respond.send(reply);
            }
            AsyncResult::DrivePush {
                actor,
                result,
                respond,
            } => {
                self.drive_sync_in_flight = false;
                let reply = match result {
                    Ok(outcome) => {
                        self.drive = Some(outcome.drive.clone());
                        self.emit("drive_synced", None, Some(&actor), None);
                        self.replay.invalidate();
                        Reply::DriveSynced(outcome)
                    }
                    Err(error) => {
                        let fault = Fault::from(error);
                        Reply::Error {
                            cause: fault.cause,
                            code: fault.code.into(),
                            message: fault.message,
                        }
                    }
                };
                let _ = respond.send(reply);
            }
            AsyncResult::BackendSwitched {
                actor,
                result,
                respond,
            } => {
                self.switch_backend_in_flight = false;
                let reply = match result {
                    Ok((next_backend, worker, rx)) => {
                        if self.stop {
                            drop(worker);
                            Reply::Error {
                                cause: None,
                                code: "conflict".into(),
                                message: "session is closing".into(),
                            }
                        } else {
                            self.finish_backend_switch(
                                next_backend,
                                Some((worker, Some(rx))),
                                &actor,
                            )
                        }
                    }
                    Err(error) => {
                        let fault = Fault::from(error);
                        Reply::Error {
                            cause: fault.cause,
                            code: fault.code.into(),
                            message: fault.message,
                        }
                    }
                };
                let _ = respond.send(reply);
            }
            AsyncResult::ColabCheckpointDeleteProbe {
                checkpoint_id,
                runtime_name,
                result,
                respond,
            } => {
                self.checkpoint_probe_in_flight = false;
                let reply = self.finish_colab_delete_probe(&checkpoint_id, &runtime_name, result);
                let _ = respond.send(reply);
            }
        }
    }

    fn send_empty_worker_rpc(&mut self, pending: PendingWorkerRpc) {
        let reply = match pending.kind {
            WorkerRpcKind::Exploration { creation } => {
                let message = if self.backend.is_colab() && creation.is_some() {
                    "Colab Explore kernel startup timed out or the runtime disconnected."
                } else {
                    "The experiment did not respond. Check the runtime connection."
                };
                if let Some(id) = creation
                    && self.guided.owners.remove(&id).is_some()
                {
                    // Cleanup is queued behind the worker's pending creation request.
                    let _ = self.request_exploration_close(&id);
                }
                Reply::Error {
                    code: "unavailable".into(),
                    cause: Some(ErrorCause::Disconnected),
                    message: message.into(),
                }
            }
            WorkerRpcKind::Variables => Reply::Variables(Vec::new()),
            WorkerRpcKind::Complete => Reply::Completions(Vec::new()),
            WorkerRpcKind::IntrospectSchema { connection } => Reply::Error {
                code: "unavailable".into(),
                message: format!(
                    "schema introspection for '{connection}' timed out or worker disconnected"
                ),
                cause: Some(ErrorCause::Disconnected),
            },
            WorkerRpcKind::CheckpointCapture(pending_capture) => self.fail_async_capture(
                *pending_capture,
                "checkpoint interrupted or worker unavailable".into(),
            ),
            WorkerRpcKind::CheckpointDownload { checkpoint_id } => self.fail_async_download(
                &checkpoint_id,
                "checkpoint download interrupted or worker unavailable".into(),
            ),
            WorkerRpcKind::CheckpointDelete { checkpoint_id } => self.fail_async_delete(
                &checkpoint_id,
                "checkpoint deletion interrupted or worker unavailable".into(),
            ),
        };
        self.complete_worker_rpc(pending.recipient, reply);
    }

    fn complete_worker_rpc(&mut self, recipient: WorkerRpcRecipient, reply: Reply) {
        match recipient {
            WorkerRpcRecipient::Client(respond) => {
                let _ = respond.send(reply);
            }
            WorkerRpcRecipient::Review(id) => self.finish_review_data(&id, reply),
        }
    }

    fn shutdown(&mut self) {
        if let Err(error) = self.branch.slot(&self.config, false) {
            self.branch.report(error);
        }
        self.fail_pending_worker_rpcs();
        self.replay.close();
        drop(self.worker.take());
        self.kernel_pid = None;
        self.kernel_rss_bytes = None;
        self.stdin_prompt = None;
        if self.discard {
            let _ = self.journal.clear(&self.recovery_path);
            if self.config.path.is_none()
                && let Some(path) = self.untitled_backing_path_for(&self.notebook)
            {
                let _ = storage::remove(&path);
            }
            self.discard = false;
        }
        let socket = client::session_socket(&self.config.root, &self.config.id);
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
            Request::Run { request_id, .. }
            | Request::EvalWithImports { request_id, .. }
            | Request::Eval { request_id, .. } => Some(request_id.clone()),
            _ => None,
        };
        let original = key.as_ref().map(|_| request.clone());
        if let Some(key) = &key {
            if key.is_empty() || key.len() > 256 {
                return Err(Fault::invalid("request ID must contain 1 to 256 bytes"));
            }
            if self.batch_requests.contains_key(key) {
                return Err(Fault::conflict(
                    "request ID was already used with different input",
                ));
            }
            if let Some((previous, id)) = self.requests.get(key) {
                if previous != &request {
                    return Err(Fault::conflict(
                        "request ID was already used with different input",
                    ));
                }
                if self.runs.contains_key(id) {
                    return Ok(if metadata {
                        self.run_reply(id)?
                    } else {
                        Reply::Run(self.runs[id].clone())
                    });
                }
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
                    | Request::EvalWithImports { .. }
                    | Request::SubmitReview { .. }
                    | Request::ResolveReview { .. }
                    | Request::RestartKernel { .. }
                    | Request::SwitchBackend { .. }
                    | Request::DriveSync { .. }
                    | Request::ClearOutputs { .. }
                    | Request::RunRange { .. }
                    | Request::MoveCell { .. }
                    | Request::DuplicateCell { .. }
                    | Request::SetCellKind { .. }
                    | Request::SplitCell { .. }
                    | Request::MergeCells { .. }
                    | Request::SetCellCollapsed { .. }
                    | Request::SetSqlMeta { .. }
                    | Request::CellBlock { .. }
                    | Request::UndoStructure
                    | Request::RedoStructure
                    | Request::RestartAndRunAll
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
            CellSubmission::Add {
                kind,
                source,
                index,
                run,
            } => Request::Add {
                kind,
                source,
                index,
                run,
            },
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
        self.guard_inherited(&request)?;
        let reply = match request {
            Request::Branch { action } => return self.branch_action(action, actor),
            Request::Explore { .. } => {
                return Err(Fault::invalid("exploration requires a worker connection"));
            }
            Request::SubmitReview { item } => return self.submit_review(item, actor),
            Request::ReviewStatus { id } => Reply::Review(self.guided.review(&id)?.clone()),
            Request::ReviewedData { id } => return self.guided.reviewed_data(&id, actor),
            Request::PendingReviews => Reply::Reviews(self.guided.pending()),
            Request::ResolveReview { id, decision } => {
                return self.resolve_review(&id, decision, actor);
            }
            Request::EndAgentTurn { turn, cancel } => {
                return self.end_agent_turn(&turn, cancel, actor);
            }
            Request::EvalWithImports { names, source, .. } => {
                reviews::check_names(&names)?;
                let run = self.enqueue(None, None, source, actor);
                self.guided.imports.insert(run.id.clone(), names);
                Reply::Run(run)
            }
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
                        | Request::Branch { .. }
                        | Request::NotebookCells { .. }
                        | Request::RunInline { .. }
                        | Request::RunMetadata { .. }
                        | Request::EvalMetadata { .. }
                        | Request::RunDetails { .. }
                        | Request::GetEdit { .. }
                        | Request::RestartKernel { .. }
                        | Request::SwitchBackend { .. }
                        | Request::ColabUpload { .. }
                        | Request::ColabDownload { .. }
                        | Request::DriveSync { .. }
                        | Request::Snapshot
                        | Request::ClearOutputs { .. }
                        | Request::RunRange { .. }
                        | Request::MoveCell { .. }
                        | Request::DuplicateCell { .. }
                        | Request::SetCellKind { .. }
                        | Request::SplitCell { .. }
                        | Request::MergeCells { .. }
                        | Request::SetCellCollapsed { .. }
                        | Request::SetSqlMeta { .. }
                        | Request::UndoStructure
                        | Request::RedoStructure
                        | Request::RestartAndRunAll
                        | Request::Variables
                        | Request::Connections
                        | Request::IntrospectSchema { .. }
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
                // A large chart or a late display can be absent from the bounded preview.
                let interactive_chart = run
                    .outputs
                    .iter()
                    .any(|out| out.data.contains_key(CHART_MIME));
                Reply::RunDetails {
                    run: self.run_state(run),
                    pause: self.pause_for_run(run),
                    outputs: stream::run_output_previews(&run.outputs),
                    interactive_chart: Some(interactive_chart),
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
            Request::HoldSession => {
                if self.config.lifetime != Lifetime::Headless {
                    let previous = self.config.lifetime;
                    self.config.lifetime = Lifetime::Headless;
                    if let Err(error) = self.persist_config() {
                        self.config.lifetime = previous;
                        return Err(error.into());
                    }
                    self.emit("session_lifetime_changed", None, Some(actor), None);
                }
                Reply::Ok
            }
            Request::Snapshot => Reply::Snapshot(self.snapshot()),
            Request::BranchSnapshot { outputs } => Reply::Snapshot(self.branch_snapshot(outputs)?),
            Request::BranchCatalogChanged { family } => {
                self.receive_branch_change(&family)?;
                Reply::Ok
            }
            Request::BranchDeletionVersion => {
                Reply::BranchDeletionVersion(self.branch_deletion_version()?)
            }
            Request::StopForBranchDeletion { expected } => {
                // No other request can edit, save or restart this child between the check and stop.
                if self.branch_deletion_version()? != expected {
                    return Err(Fault::conflict(
                        "The branch changed. Review deletion again.",
                    ));
                }
                self.stop = true;
                Reply::Ok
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
            Request::ExperimentEvidence {
                notebook,
                references,
            } => self.experiment_evidence(&notebook, references, actor)?,
            Request::ExecutionHistory { cell, before } => {
                let (executions, next_before) = match self.execution_history()? {
                    Some(history) => history.page(cell.as_deref(), before.as_deref())?,
                    None => (Vec::new(), None),
                };
                Reply::ExecutionHistory {
                    executions,
                    next_before,
                }
            }
            Request::GetExecution { id } => {
                if !executions::valid_id(&id) {
                    return Err(Fault::invalid("invalid execution ID"));
                }
                let execution = match self.execution_history()? {
                    Some(history) => history.read(&id)?,
                    None => None,
                };
                Reply::Execution(execution.ok_or_else(|| Fault::missing("execution not found"))?)
            }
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
                                event.output = self
                                    .runs
                                    .get(run)
                                    .and_then(|run| run.outputs.get(index))
                                    .cloned();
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
            Request::Add {
                kind,
                source,
                index,
                run,
            } => {
                if !kind.is_executable() && run.is_some() {
                    return Err(Fault::invalid("markdown cells cannot be executed"));
                }
                let index = index.unwrap_or(self.notebook.cells.len());
                if index > self.notebook.cells.len() {
                    return Err(Fault::invalid("cell position is out of range"));
                }
                let before = self.capture_structure();
                let view = self.insert_kind(kind, source, index);
                if let Err(error) =
                    self.change(CellMutation::Add, actor, &view.id, index, None, edit_key)
                {
                    self.notebook.cells.remove(index);
                    self.revisions.remove(&view.id);
                    return Err(error.into());
                }
                self.push_structure_undo(before, actor);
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
                if run.is_some() && !self.notebook.cells[index].kind.is_executable() {
                    return Err(Fault::invalid("markdown cells cannot be executed"));
                }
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
                let before = self.capture_structure();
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
                self.push_structure_undo(before, actor);
                Reply::Ok
            }
            Request::Run { cell, revision, .. } => {
                let index = self.require_cell(&cell, revision)?;
                if !self.notebook.cells[index].kind.is_executable() {
                    return Err(Fault::invalid("markdown cells cannot be executed"));
                }
                let source = self.notebook.cells[index].source.clone();
                Reply::Run(self.enqueue(Some(cell), Some(revision), source, actor))
            }
            Request::Eval { source, .. } => Reply::Run(self.enqueue(None, None, source, actor)),
            Request::RestartKernel { python } => self.restart_kernel(python, actor)?,
            Request::SwitchBackend { target } => self.switch_backend(target, actor)?,
            Request::ColabUpload {
                local_path,
                remote_path,
            } => self.colab_upload(local_path, remote_path)?,
            Request::ColabDownload {
                remote_path,
                local_path,
            } => self.colab_download(remote_path, local_path)?,
            Request::DriveSync {
                force,
                pull,
                discard_local,
            } => self.drive_sync(force, pull, discard_local, actor)?,
            Request::ClearOutputs { cell } => self.clear_outputs(cell, actor)?,
            Request::RunRange {
                scope,
                cell,
                request_id,
            } => self.run_range(scope, cell, request_id, actor)?,
            Request::MoveCell {
                cell,
                revision,
                target,
            } => self.move_cell(cell, revision, target, actor)?,
            Request::DuplicateCell { cell, revision } => {
                self.duplicate_cell(&cell, revision, actor, edit_key)?
            }
            Request::SetCellKind {
                cell,
                revision,
                kind,
            } => self.set_cell_kind(cell, revision, kind, actor)?,
            Request::SplitCell {
                id,
                offset,
                expected_revision,
            } => self.split_cell(id, offset, expected_revision, actor)?,
            Request::MergeCells {
                id,
                expected_revision,
            } => self.merge_cells(id, expected_revision, actor)?,
            Request::SetCellCollapsed {
                id,
                collapsed,
                output_collapsed,
            } => self.set_cell_collapsed(id, collapsed, output_collapsed, actor)?,
            Request::SetSqlMeta {
                id,
                connection,
                into,
            } => self.set_sql_meta(id, connection, into, actor)?,
            Request::CellBlock { cells, operation } => self.cell_block(cells, operation, actor)?,
            Request::UndoStructure => self.restore_structure(actor, StructureAction::Undo)?,
            Request::RedoStructure => self.restore_structure(actor, StructureAction::Redo)?,
            Request::RestartAndRunAll => self.restart_and_run_all(actor)?,
            Request::Variables => Reply::Variables(Vec::new()),
            Request::Connections => {
                let configs = self
                    .list_sql_connections()
                    .map_err(|err| Fault::invalid(format!("{err:#}")))?;
                let summaries = configs.iter().map(ConnectionSummary::from).collect();
                Reply::Connections(summaries)
            }
            Request::IntrospectSchema {
                connection,
                refresh,
            } => {
                let config = self
                    .resolve_sql_connection(Some(&connection))
                    .map_err(|err| Fault::missing(format!("{err:#}")))?;
                if !refresh && let Ok(Some(cached)) = self.load_schema_cache(&config.name) {
                    Reply::Schema(cached)
                } else {
                    return Err(Fault::invalid(
                        "schema introspection requires a running session worker",
                    ));
                }
            }
            Request::Complete { cell, .. } => {
                if !self.notebook.cells.iter().any(|entry| entry.id == cell) {
                    return Err(Fault::missing("cell not found"));
                }
                Reply::Completions(Vec::new())
            }
            Request::StdinReply { run, text } => self.stdin_reply(run, text, actor)?,
            Request::WidgetUpdate { widget_id, value } => {
                self.widget_update(widget_id, value, actor)?
            }
            Request::Keep { id } => {
                if let Some(cell_id) = self.kept.get(&id).cloned() {
                    if let Some(cell) = self.notebook.cells.iter().find(|entry| entry.id == cell_id)
                    {
                        return Ok(Reply::Cell(self.cell_view(cell)));
                    }
                    self.kept.remove(&id);
                }
                let run = self.get_run(&id)?.clone();
                if run.cell.is_some() || !run.started || run.outcome.is_none() {
                    return Err(Fault::invalid("only completed scratch runs can be kept"));
                }
                let before = self.capture_structure();
                let cell = self.insert(run.source, self.notebook.cells.len());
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
                self.push_structure_undo(before, actor);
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
            Request::Save {
                revision,
                path,
                overwrite,
                strip_outputs,
            } => self.save(revision, path.as_deref(), overwrite, strip_outputs, actor)?,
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
                    self.undo_stack.clear();
                    self.redo_stack.clear();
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
            EditOperation::Add { kind, source } => (
                Request::Add {
                    kind,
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
        self.insert_kind(CellKind::Code, source, index)
    }

    fn insert_kind(&mut self, kind: CellKind, source: String, index: usize) -> Cell {
        let cell = StoredCell::new_with_kind(kind, source);
        self.revisions.insert(cell.id.clone(), 1);
        let view = self.cell_view(&cell);
        self.notebook.cells.insert(index, cell);
        view
    }

    fn persist_config(&self) -> Result<()> {
        let path = self.config.root.join(format!("{}.server", self.config.id));
        storage::write_json(&path, &self.config)
    }

    fn restart_kernel(&mut self, python: Option<PathBuf>, actor: &str) -> Response {
        if self.has_checkpoint_in_flight()
            || self.switch_backend_in_flight
            || self.drive_sync_in_flight
        {
            return Err(Fault::conflict(
                "wait for the in-flight backend switch, sync, or checkpoint operation to finish",
            ));
        }
        if let Some(path) = python {
            let (version, resolved) =
                client::resolve_python_with_version(Some(&path), &self.config.cwd)?;
            self.config.explicit_python = Some(resolved.clone());
            self.config.python = resolved;
            self.python_version = Some(version);
            self.python_verified = true;
            self.backend = crate::colab::KernelBackend::Local;
            self.pending_colab_restart = false;
            self.persist_config()?;
        } else if self.backend.is_colab() {
            self.pending_colab_restart = true;
        }
        self.branch.last = None;
        self.guided = AgentState::default();
        self.worker_generation += 1;
        drop(self.worker.take());
        self.fail_pending_worker_rpcs();
        self.kernel_pid = None;
        self.kernel_rss_bytes = None;
        self.stdin_prompt = None;
        self.vars_generation += 1;
        if let Some(active) = self.active.clone() {
            self.finish_run(&active, Outcome::Interrupted, PauseReason::RunFailed, false);
        }
        while let Some(pending_id) = self.pending.pop_front() {
            if let Some(run) = self.runs.get_mut(&pending_id) {
                run.outcome = Some(Outcome::Canceled);
            }
            self.emit("run_canceled", Some(&pending_id), Some(actor), None);
        }
        self.pause = None;
        self.execution_count = 0;
        self.results.clear();
        self.prune_runs(None);
        self.emit("kernel_restarted", None, Some(actor), None);
        self.replay.invalidate();
        Ok(Reply::Ok)
    }

    fn finish_backend_switch(
        &mut self,
        next_backend: crate::colab::KernelBackend,
        next_worker: Option<(Worker, Option<Receiver<WorkerEvent>>)>,
        actor: &str,
    ) -> Reply {
        self.branch.last = None;
        self.guided = AgentState::default();
        self.worker_generation += 1;
        drop(self.worker.take());
        self.fail_pending_worker_rpcs();
        self.kernel_pid = None;
        self.kernel_rss_bytes = None;
        self.stdin_prompt = None;
        self.pending_colab_restart = false;
        self.backend = next_backend;
        if let Some((worker, rx)) = next_worker {
            self.install_worker(worker);
            if let Some(rx) = rx {
                self.spawn_worker_forwarder(self.worker_generation, rx);
            }
        }

        self.vars_generation += 1;
        if let Some(active) = self.active.clone() {
            self.finish_run(&active, Outcome::Interrupted, PauseReason::RunFailed, false);
        }
        while let Some(pending_id) = self.pending.pop_front() {
            if let Some(run) = self.runs.get_mut(&pending_id) {
                run.outcome = Some(Outcome::Canceled);
            }
            self.emit("run_canceled", Some(&pending_id), Some(actor), None);
        }
        self.pause = None;
        self.execution_count = 0;
        self.results.clear();
        self.prune_runs(None);
        self.emit("backend_switched", None, Some(actor), None);
        self.replay.invalidate();
        Reply::Snapshot(self.snapshot())
    }

    fn switch_backend(&mut self, target: crate::colab::KernelTarget, actor: &str) -> Response {
        if self.has_checkpoint_in_flight()
            || self.switch_backend_in_flight
            || self.drive_sync_in_flight
        {
            return Err(Fault::conflict(
                "wait for the in-flight backend switch, sync, or checkpoint operation to finish",
            ));
        }
        let py_hint =
            (!self.config.python.as_os_str().is_empty()).then_some(self.config.python.as_path());
        let mut allocation = None;
        let next_backend = match target {
            crate::colab::KernelTarget::Sandbox => crate::colab::KernelBackend::Sandbox,
            crate::colab::KernelTarget::Local { python } => {
                if let Some(path) = python {
                    let (version, resolved) =
                        client::resolve_python_with_version(Some(&path), &self.config.cwd)?;
                    self.config.explicit_python = Some(resolved.clone());
                    self.config.python = resolved;
                    self.python_version = Some(version);
                    self.python_verified = true;
                    self.persist_config()?;
                }
                crate::colab::KernelBackend::Local
            }
            crate::colab::KernelTarget::ColabExisting { runtime_name } => {
                let rt = crate::colab::get_runtime(py_hint, &runtime_name)?;
                rt.to_backend()
            }
            crate::colab::KernelTarget::ColabNew {
                variant,
                accelerator,
                shape,
            } => {
                let spec = crate::colab::ColabRuntimeSpec {
                    variant,
                    accelerator,
                    shape,
                };
                let (rt, requested) =
                    crate::colab::allocate_runtime(py_hint, &spec, self.backend.runtime_name())?;
                allocation = Some(requested);
                rt.to_backend()
            }
        };
        let next_worker = if matches!(next_backend, crate::colab::KernelBackend::Local) {
            None
        } else {
            let worker = self.launch_worker(&next_backend, false).map_err(|error| {
                if let Some(allocation) = allocation {
                    let py_hint = (!self.config.python.as_os_str().is_empty())
                        .then_some(self.config.python.as_path());
                    allocation.startup_failed(py_hint, error)
                } else {
                    error
                }
            })?;
            Some((worker, None))
        };
        Ok(self.finish_backend_switch(next_backend, next_worker, actor))
    }

    fn colab_upload(&self, local_path: PathBuf, remote_path: String) -> Response {
        let runtime_name = self
            .backend
            .runtime_name()
            .ok_or_else(|| Fault::conflict("session is not attached to a Google Colab runtime"))?;
        let py_hint =
            (!self.config.python.as_os_str().is_empty()).then_some(self.config.python.as_path());
        let report = crate::colab::upload_file(py_hint, runtime_name, &local_path, &remote_path)?;
        Ok(Reply::ColabTransfer(report))
    }

    fn colab_download(&self, remote_path: String, local_path: PathBuf) -> Response {
        let runtime_name = self
            .backend
            .runtime_name()
            .ok_or_else(|| Fault::conflict("session is not attached to a Google Colab runtime"))?;
        let py_hint =
            (!self.config.python.as_os_str().is_empty()).then_some(self.config.python.as_path());
        let report = crate::colab::download_file(py_hint, runtime_name, &remote_path, &local_path)?;
        Ok(Reply::ColabTransfer(report))
    }

    fn ensure_drive_pull_safe(&self, path: &Path, discard_local: bool) -> Result<(), Fault> {
        if self.active.is_some() || !self.pending.is_empty() || self.pause.is_some() {
            return Err(Fault::conflict(
                "wait for active or queued runs to finish before pulling from Google Drive",
            ));
        }
        if !discard_local {
            if self.revision != self.saved {
                return Err(Fault::conflict(
                    "save or discard unsaved notebook edits before pulling from Google Drive",
                ));
            }
            if !self.drafts.is_empty() || !self.recovered_drafts.is_empty() {
                return Err(Fault::conflict(
                    "discard or commit active editor drafts before pulling from Google Drive",
                ));
            }
        }
        if let Some(expected_hash) = self.file_hash.as_deref() {
            let bytes =
                fs::read(path).context("read local notebook before pulling from Google Drive")?;
            if storage::digest(&bytes) != expected_hash {
                return Err(Fault::changed(
                    ErrorCause::FileChanged,
                    "local notebook changed on disk; save a copy or reopen before pulling from Google Drive",
                ));
            }
        }
        Ok(())
    }

    fn reload_after_drive_pull(
        &mut self,
        path: &Path,
        outcome: crate::drive::DriveSyncOutcome,
        actor: &str,
    ) -> Response {
        let (notebook, hash) = storage::read_notebook(path)?;
        self.revisions = notebook
            .cells
            .iter()
            .map(|cell| (cell.id.clone(), cell.source_revision()))
            .collect();
        self.notebook = notebook;
        self.file_hash = Some(hash);
        self.revision += 1;
        self.saved = self.revision;
        self.results.clear();
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.kept.clear();
        self.drafts.clear();
        self.recovered_drafts.clear();
        self.loaded_output_generation = self.sequence + 1;
        self.cell_output_generations.clear();
        let _ = self.checkpoint();
        self.drive = Some(outcome.drive.clone());
        self.emit("drive_synced", None, Some(actor), None);
        self.replay.invalidate();
        Ok(Reply::DriveSynced(outcome))
    }

    fn drive_sync(
        &mut self,
        force: bool,
        pull: bool,
        discard_local: bool,
        actor: &str,
    ) -> Response {
        let path =
            self.config.path.clone().ok_or_else(|| {
                Fault::conflict("save the notebook before syncing with Google Drive")
            })?;
        let py_hint =
            (!self.config.python.as_os_str().is_empty()).then_some(self.config.python.clone());
        if pull {
            self.ensure_drive_pull_safe(&path, discard_local)?;
            let staged = crate::drive::stage_drive_pull(py_hint.as_deref(), &path, discard_local)?;
            let outcome = crate::drive::commit_drive_pull(staged, discard_local)?;
            return self.reload_after_drive_pull(&path, outcome, actor);
        }
        if self.revision != self.saved {
            self.save(self.revision, None, false, false, actor)?;
        }
        let outcome = crate::drive::sync_notebook(py_hint.as_deref(), &path, force, false)?;
        self.drive = Some(outcome.drive.clone());
        self.emit("drive_synced", None, Some(actor), None);
        self.replay.invalidate();
        Ok(Reply::DriveSynced(outcome))
    }

    fn clear_outputs(&mut self, cell: Option<String>, actor: &str) -> Response {
        if let Some(id) = cell {
            let index = self
                .notebook
                .cells
                .iter()
                .position(|cell| cell.id == id)
                .ok_or_else(|| Fault::missing("cell not found"))?;
            let old_outputs = self.notebook.cells[index].outputs.clone();
            let old_meta = self.notebook.cells[index].meta.clone();
            self.notebook.cells[index].clear_result();
            self.revision += 1;
            if let Err(error) = self.persist(Entry::ClearOutputs {
                cell: Some(id.clone()),
            }) {
                self.notebook.cells[index].outputs = old_outputs;
                self.notebook.cells[index].meta = old_meta;
                self.revision -= 1;
                return Err(error.into());
            }
            self.results.remove(&id);
            self.cell_output_generations.insert(id, self.sequence + 1);
            let change = self.cell_upsert(index);
            self.record_event(
                "outputs_cleared",
                None,
                Some(self.actor(actor)),
                None,
                Some(change),
                None,
            );
            return Ok(Reply::Ok);
        }
        let backup: Vec<_> = self
            .notebook
            .cells
            .iter()
            .map(|cell| (cell.outputs.clone(), cell.meta.clone()))
            .collect();
        for cell in &mut self.notebook.cells {
            cell.clear_result();
        }
        self.revision += 1;
        if let Err(error) = self.persist(Entry::ClearOutputs { cell: None }) {
            for (cell, (outputs, meta)) in self.notebook.cells.iter_mut().zip(backup) {
                cell.outputs = outputs;
                cell.meta = meta;
            }
            self.revision -= 1;
            return Err(error.into());
        }
        self.results.clear();
        self.loaded_output_generation = self.sequence + 1;
        self.cell_output_generations.clear();
        self.emit("outputs_cleared", None, Some(actor), None);
        self.replay.invalidate();
        Ok(Reply::Ok)
    }

    fn run_range(
        &mut self,
        scope: RunScope,
        cell: Option<String>,
        request_id: String,
        actor: &str,
    ) -> Response {
        if request_id.is_empty() || request_id.len() > 256 {
            return Err(Fault::invalid("request ID must contain 1 to 256 bytes"));
        }
        let original = Request::RunRange {
            scope,
            cell: cell.clone(),
            request_id: request_id.clone(),
        };
        if self.requests.contains_key(&request_id) {
            return Err(Fault::conflict(
                "request ID was already used with different input",
            ));
        }
        if let Some((previous, ids)) = self.batch_requests.get(&request_id) {
            if previous != &original {
                return Err(Fault::conflict(
                    "request ID was already used with different input",
                ));
            }
            if ids.iter().all(|id| self.runs.contains_key(id)) {
                return Ok(Reply::Runs(
                    ids.iter().map(|id| self.runs[id].clone()).collect(),
                ));
            }
        }
        let range = match scope {
            RunScope::All => {
                if cell.is_some() {
                    return Err(Fault::invalid("run_all does not accept a cell ID"));
                }
                0..self.notebook.cells.len()
            }
            RunScope::Above => {
                let id = cell
                    .as_deref()
                    .ok_or_else(|| Fault::invalid("run_above requires a cell ID"))?;
                let pos = self
                    .notebook
                    .cells
                    .iter()
                    .position(|cell| cell.id == id)
                    .ok_or_else(|| Fault::missing("cell not found"))?;
                0..pos
            }
            RunScope::Below => {
                let id = cell
                    .as_deref()
                    .ok_or_else(|| Fault::invalid("run_below requires a cell ID"))?;
                let pos = self
                    .notebook
                    .cells
                    .iter()
                    .position(|cell| cell.id == id)
                    .ok_or_else(|| Fault::missing("cell not found"))?;
                pos..self.notebook.cells.len()
            }
        };
        self.queue_range(
            range.start.max(self.branch.inherited).min(range.end)..range.end,
            request_id,
            original,
            actor,
        )
    }

    fn queue_range(
        &mut self,
        range: std::ops::Range<usize>,
        request_id: String,
        original: Request,
        actor: &str,
    ) -> Response {
        let targets: Vec<_> = self.notebook.cells[range]
            .iter()
            .filter(|cell| cell.kind.is_executable())
            .map(|cell| {
                (
                    cell.id.clone(),
                    self.revisions[&cell.id],
                    cell.source.clone(),
                )
            })
            .collect();
        let mut queued = Vec::with_capacity(targets.len());
        let mut ids = Vec::with_capacity(targets.len());
        for (id, revision, source) in targets {
            let run = self.enqueue(Some(id), Some(revision), source, actor);
            ids.push(run.id.clone());
            queued.push(run);
        }
        self.batch_requests.insert(request_id, (original, ids));
        Ok(Reply::Runs(queued))
    }

    fn capture_structure(&self) -> StructureSnapshot {
        let content_bytes = self
            .notebook
            .cells
            .iter()
            .map(|cell| {
                cell.source.len()
                    + cell
                        .outputs
                        .iter()
                        .map(|out| {
                            out.text.as_ref().map_or(0, String::len)
                                + out.data.values().map(String::len).sum::<usize>()
                                + out.traceback.iter().map(String::len).sum::<usize>()
                        })
                        .sum::<usize>()
            })
            .sum();
        StructureSnapshot {
            content_bytes,
            worker_generation: self.worker_generation,
            undo: None,
            cells: self.notebook.cells.clone(),
            revisions: self.revisions.clone(),
            results: self.results.clone(),
            kept: self.kept.clone(),
        }
    }

    // Each snapshot owns the saved results. Retain at least the last action,
    // even if a single chart-heavy notebook exceeds the history budget.
    fn retain_structure(stack: &mut VecDeque<StructureSnapshot>, snapshot: StructureSnapshot) {
        const HISTORY_CONTENT_BYTES: usize = 256 * 1024 * 1024;
        stack.push_back(snapshot);
        let mut bytes = stack.iter().map(|s| s.content_bytes).sum::<usize>();
        while stack.len() > 1 && (stack.len() > MAX_STRUCTURE_UNDO || bytes > HISTORY_CONTENT_BYTES)
        {
            bytes -= stack
                .pop_front()
                .expect("nonempty undo history")
                .content_bytes;
        }
    }

    fn push_structure_undo(&mut self, mut snapshot: StructureSnapshot, actor: &str) {
        snapshot.undo = Some(self.structure_guard(actor));
        Self::retain_structure(&mut self.undo_stack, snapshot);
        self.redo_stack.clear();
    }

    fn move_cell(
        &mut self,
        cell: String,
        revision: u64,
        target: MoveTarget,
        actor: &str,
    ) -> Response {
        let pos = self.require_cell(&cell, revision)?;
        let len = self.notebook.cells.len();
        let dest = match target {
            MoveTarget::Up => pos.saturating_sub(1),
            MoveTarget::Down => (pos + 1).min(len - 1),
            MoveTarget::Index { index } => {
                if index >= len {
                    return Err(Fault::invalid("cell position is out of range"));
                }
                index
            }
        };
        if dest < self.branch.inherited {
            return Err(Fault::conflict("Inherited cells are read-only."));
        }
        if dest == pos {
            return Ok(Reply::Ok);
        }
        let before = self.capture_structure();
        let moved = self.notebook.cells.remove(pos);
        self.notebook.cells.insert(dest, moved);
        self.revision += 1;
        if let Err(error) = self.persist(Entry::Move {
            id: cell.clone(),
            index: dest,
        }) {
            let reverted = self.notebook.cells.remove(dest);
            self.notebook.cells.insert(pos, reverted);
            self.revision -= 1;
            return Err(error.into());
        }
        self.push_structure_undo(before, actor);
        self.record_event(
            "cell_moved",
            None,
            Some(self.actor(actor)),
            None,
            Some(CellChange::Move {
                id: cell,
                index: dest,
            }),
            None,
        );
        Ok(Reply::Ok)
    }

    fn duplicate_cell(
        &mut self,
        cell: &str,
        revision: u64,
        actor: &str,
        edit_key: Option<RequestKey>,
    ) -> Response {
        let pos = self.require_cell(cell, revision)?;
        let kind = self.notebook.cells[pos].kind;
        let source = self.notebook.cells[pos].source.clone();
        let sql_conn = self.notebook.cells[pos].sql_connection();
        let sql_into = self.notebook.cells[pos].sql_into();
        let index = pos + 1;
        let before = self.capture_structure();
        let mut copy = StoredCell::new_with_kind(kind, source);
        if kind == CellKind::Sql {
            copy.set_sql_connection(sql_conn);
            copy.set_sql_into(sql_into);
        }
        self.revisions.insert(copy.id.clone(), 1);
        let view = self.cell_view(&copy);
        self.notebook.cells.insert(index, copy);
        if let Err(error) = self.change(CellMutation::Add, actor, &view.id, index, None, edit_key) {
            self.notebook.cells.remove(index);
            self.revisions.remove(&view.id);
            return Err(error.into());
        }
        self.push_structure_undo(before, actor);
        Ok(Reply::Cell(view))
    }

    fn set_cell_kind(
        &mut self,
        cell: String,
        revision: u64,
        kind: CellKind,
        actor: &str,
    ) -> Response {
        let index = self.require_cell(&cell, revision)?;
        if self.notebook.cells[index].kind == kind {
            return Ok(Reply::Cell(self.cell_view(&self.notebook.cells[index])));
        }
        let before = self.capture_structure();
        let old_kind = self.notebook.cells[index].kind;
        let old_outputs = self.notebook.cells[index].outputs.clone();
        let old_meta = self.notebook.cells[index].meta.clone();
        let next_revision = revision + 1;
        self.notebook.cells[index].kind = kind;
        if kind == CellKind::Markdown {
            self.notebook.cells[index].clear_result();
        }
        self.notebook.cells[index].set_source_revision(next_revision);
        self.revisions.insert(cell.clone(), next_revision);
        self.revision += 1;
        if let Err(error) = self.persist(Entry::SetKind {
            id: cell.clone(),
            kind,
            revision: next_revision,
        }) {
            self.notebook.cells[index].kind = old_kind;
            self.notebook.cells[index].outputs = old_outputs;
            self.notebook.cells[index].meta = old_meta;
            self.revisions.insert(cell, revision);
            self.revision -= 1;
            return Err(error.into());
        }
        self.push_structure_undo(before, actor);
        if kind == CellKind::Markdown {
            self.results.remove(&cell);
            self.cell_output_generations.insert(cell, self.sequence + 1);
        }
        let change = self.cell_upsert(index);
        self.record_event(
            "cell_kind_changed",
            None,
            Some(self.actor(actor)),
            None,
            Some(change),
            None,
        );
        Ok(Reply::Cell(self.cell_view(&self.notebook.cells[index])))
    }

    fn split_cell(
        &mut self,
        id: String,
        offset: usize,
        expected_revision: Option<u64>,
        actor: &str,
    ) -> Response {
        let index = self
            .notebook
            .cells
            .iter()
            .position(|cell| cell.id == id)
            .ok_or_else(|| Fault::missing("cell not found"))?;
        let current_rev = self.revisions[&id];
        if let Some(expected) = expected_revision
            && current_rev != expected
        {
            return Err(Fault::changed(
                ErrorCause::CellChanged,
                format!("cell revision is {current_rev}, expected {expected}"),
            ));
        }
        let source = self.notebook.cells[index].source.clone();
        if offset > source.len() {
            return Err(Fault::invalid("split offset is out of range"));
        }
        let split_at = source.floor_char_boundary(offset);
        let (raw_top, raw_bottom) = source.split_at(split_at);
        let (top, bottom) = if let Some(stripped) = raw_top.strip_suffix('\n') {
            (stripped.to_owned(), raw_bottom.to_owned())
        } else if let Some(stripped) = raw_bottom.strip_prefix('\n') {
            (raw_top.to_owned(), stripped.to_owned())
        } else {
            (raw_top.to_owned(), raw_bottom.to_owned())
        };

        let before = self.capture_structure();
        let kind = self.notebook.cells[index].kind;
        let sql_conn = self.notebook.cells[index].sql_connection();
        let next_rev = current_rev + 1;
        self.notebook.cells[index].source = top;
        self.notebook.cells[index].set_source_revision(next_rev);
        self.revisions.insert(id, next_rev);

        let mut lower = StoredCell::new_with_kind(kind, bottom);
        if kind == CellKind::Sql {
            lower.set_sql_connection(sql_conn);
        }
        self.revisions.insert(lower.id.clone(), 1);
        self.notebook.cells.insert(index + 1, lower);
        self.revision += 1;

        if let Err(error) = self.checkpoint() {
            self.notebook.cells = before.cells;
            self.revisions = before.revisions;
            self.results = before.results;
            self.revision -= 1;
            return Err(error.into());
        }
        self.push_structure_undo(before, actor);
        self.loaded_output_generation = self.sequence + 1;
        self.cell_output_generations.clear();
        let lower_view = self.cell_view(&self.notebook.cells[index + 1]);
        self.emit("cell_split", None, Some(actor), None);
        self.replay.invalidate();
        Ok(Reply::Cell(lower_view))
    }

    fn merge_cells(&mut self, id: String, expected_revision: Option<u64>, actor: &str) -> Response {
        let index = self
            .notebook
            .cells
            .iter()
            .position(|cell| cell.id == id)
            .ok_or_else(|| Fault::missing("cell not found"))?;
        let current_rev = self.revisions[&id];
        if let Some(expected) = expected_revision
            && current_rev != expected
        {
            return Err(Fault::changed(
                ErrorCause::CellChanged,
                format!("cell revision is {current_rev}, expected {expected}"),
            ));
        }
        if index + 1 >= self.notebook.cells.len() {
            return Err(Fault::invalid("no cell below to merge with"));
        }

        let before = self.capture_structure();
        let next = self.notebook.cells.remove(index + 1);
        let next_id = next.id.clone();
        let next_rev = current_rev + 1;
        let merged_source = format!("{}\n{}", self.notebook.cells[index].source, next.source);
        self.notebook.cells[index].source = merged_source;
        self.notebook.cells[index].set_source_revision(next_rev);
        self.revisions.insert(id, next_rev);
        self.revisions.remove(&next_id);
        self.results.remove(&next_id);
        self.revision += 1;

        if let Err(error) = self.checkpoint() {
            self.notebook.cells = before.cells;
            self.revisions = before.revisions;
            self.results = before.results;
            self.revision -= 1;
            return Err(error.into());
        }
        self.kept.retain(|_, kept_cell| kept_cell != &next_id);
        self.push_structure_undo(before, actor);
        self.loaded_output_generation = self.sequence + 1;
        self.cell_output_generations.clear();
        let merged_view = self.cell_view(&self.notebook.cells[index]);
        self.emit("cells_merged", None, Some(actor), None);
        self.replay.invalidate();
        Ok(Reply::Cell(merged_view))
    }

    fn set_cell_collapsed(
        &mut self,
        id: String,
        collapsed: Option<bool>,
        output_collapsed: Option<bool>,
        actor: &str,
    ) -> Response {
        let index = self
            .notebook
            .cells
            .iter()
            .position(|cell| cell.id == id)
            .ok_or_else(|| Fault::missing("cell not found"))?;
        let old_meta = self.notebook.cells[index].meta.clone();
        if let Some(flag) = collapsed {
            self.notebook.cells[index].set_collapsed(flag);
        }
        if let Some(flag) = output_collapsed {
            self.notebook.cells[index].set_output_collapsed(flag);
        }
        if self.notebook.cells[index].meta == old_meta {
            return Ok(Reply::Cell(self.cell_view(&self.notebook.cells[index])));
        }
        self.revision += 1;
        if let Err(error) = self.persist(Entry::SetMeta {
            id: id.clone(),
            meta: self.notebook.cells[index].meta.clone(),
        }) {
            self.notebook.cells[index].meta = old_meta;
            self.revision -= 1;
            return Err(error.into());
        }
        let change = self.cell_upsert(index);
        self.record_event(
            "cell_collapsed_changed",
            None,
            Some(self.actor(actor)),
            None,
            Some(change),
            None,
        );
        Ok(Reply::Cell(self.cell_view(&self.notebook.cells[index])))
    }

    fn set_sql_meta(
        &mut self,
        id: String,
        connection: Option<String>,
        into: Option<String>,
        actor: &str,
    ) -> Response {
        let index = self
            .notebook
            .cells
            .iter()
            .position(|cell| cell.id == id)
            .ok_or_else(|| Fault::missing("cell not found"))?;
        let old_meta = self.notebook.cells[index].meta.clone();
        self.notebook.cells[index].set_sql_connection(connection);
        self.notebook.cells[index].set_sql_into(into);
        if self.notebook.cells[index].meta == old_meta {
            return Ok(Reply::Cell(self.cell_view(&self.notebook.cells[index])));
        }
        let old_revision = self.revisions[&id];
        self.notebook.cells[index].set_source_revision(old_revision + 1);
        self.revisions.insert(id.clone(), old_revision + 1);
        self.revision += 1;
        if let Err(error) = self.persist(Entry::SetMeta {
            id: id.clone(),
            meta: self.notebook.cells[index].meta.clone(),
        }) {
            self.notebook.cells[index].meta = old_meta;
            self.revisions.insert(id, old_revision);
            self.revision -= 1;
            return Err(error.into());
        }
        let change = self.cell_upsert(index);
        self.record_event(
            "cell_sql_meta_changed",
            None,
            Some(self.actor(actor)),
            None,
            Some(change),
            None,
        );
        Ok(Reply::Cell(self.cell_view(&self.notebook.cells[index])))
    }

    fn restart_and_run_all(&mut self, actor: &str) -> Response {
        self.restart_kernel(None, actor)?;
        let targets: Vec<_> = self
            .editable_code()
            .map(|cell| {
                (
                    cell.id.clone(),
                    self.revisions[&cell.id],
                    cell.source.clone(),
                )
            })
            .collect();
        let mut queued = Vec::with_capacity(targets.len());
        for (id, revision, source) in targets {
            queued.push(self.enqueue(Some(id), Some(revision), source, actor));
        }
        Ok(Reply::Runs(queued))
    }

    fn stdin_reply(&mut self, run: String, text: String, actor: &str) -> Response {
        if self.active.as_deref() != Some(run.as_str())
            || self.stdin_prompt.as_ref().map(|p| p.run.as_str()) != Some(run.as_str())
        {
            return Err(Fault::conflict("no pending stdin prompt for run"));
        }
        let worker = self
            .worker
            .as_ref()
            .ok_or_else(|| Fault::conflict("Python interpreter is unavailable"))?;
        if worker.info().extended {
            worker.stdin_reply(&run, &text)?;
        }
        self.stdin_prompt = None;
        self.emit("stdin_replied", Some(&run), Some(actor), None);
        Ok(Reply::Ok)
    }

    fn widget_update(&mut self, widget_id: String, value: Value, actor: &str) -> Response {
        if widget_id.is_empty() {
            return Err(Fault::invalid("widget_id cannot be empty"));
        }
        if let Some(worker) = self.worker.as_ref()
            && worker.info().extended
        {
            worker.widget_update(&widget_id, &value)?;
        }
        self.vars_generation += 1;
        self.emit("widget_updated", None, Some(actor), None);
        Ok(Reply::Ok)
    }

    fn cell_view(&self, cell: &StoredCell) -> Cell {
        let result = self.results.get(&cell.id).copied();
        cell.view(
            self.revisions[&cell.id],
            result,
            result.is_none() && !cell.outputs.is_empty(),
        )
    }

    fn require_cell_reference(&self, id: &str, revision: u64) -> std::result::Result<usize, Fault> {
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

    fn require_cell(&self, id: &str, revision: u64) -> std::result::Result<usize, Fault> {
        let index = self.require_cell_reference(id, revision)?;
        if index < self.branch.inherited {
            return Err(Fault::conflict("Inherited cells are read-only."));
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
        if let Some(cell_id) = &cell
            && let Some(sql) = self
                .notebook
                .cells
                .iter()
                .find(|c| &c.id == cell_id)
                .and_then(SqlRunSpec::from_cell)
        {
            self.run_sql.insert(id.clone(), sql);
        }
        let run = Run {
            id: id.clone(),
            cell,
            revision,
            source,
            actor: actor.into(),
            started: false,
            outcome: None,
            outputs: vec![],
            duration_ms: None,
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
        self.guided.experiments.remove(id);
        self.guided.imports.remove(id);
        self.runs.get_mut(id).expect("pending run exists").outcome = Some(Outcome::Canceled);
        if self
            .pause
            .as_ref()
            .is_some_and(|pause| pause.run == id && pause.reason == PauseReason::SourceChanged)
        {
            self.pause = None;
        }
        self.emit("run_canceled", Some(id), Some(actor), None);
        self.prune_runs(Some(id));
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
                return Err(Fault::changed(
                    ErrorCause::CellChanged,
                    "queued source is stale. Run the current revision or cancel",
                ));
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
                if !cell.kind.is_executable() {
                    return Err(Fault::invalid("markdown cells cannot be executed"));
                }
                if let Some(sql) = SqlRunSpec::from_cell(cell) {
                    self.run_sql.insert(pause.run.clone(), sql);
                } else {
                    self.run_sql.remove(&pause.run);
                }
                run.source = cell.source.clone();
                run.revision = current;
            }
        }
        self.pause = None;
        self.emit(
            "current_source_selected",
            Some(&pause.run),
            Some(actor),
            None,
        );
        Ok(())
    }

    fn advance(&mut self) {
        if self.stop
            || self.active.is_some()
            || self.has_checkpoint_in_flight()
            || self.switch_backend_in_flight
            || self.drive_sync_in_flight
        {
            return;
        }
        let Some(id) = self
            .pending
            .front()
            .filter(|_| self.pause.is_none())
            .cloned()
        else {
            if self.branch.waiting
                && let Err(error) = self.branch.slot(&self.config, false)
            {
                self.branch.report(error);
            }
            return;
        };
        let run = &self.runs[&id];
        if let Some(cell) = &run.cell {
            let current = self.revisions.get(cell).copied();
            let stored = self
                .notebook
                .cells
                .iter()
                .find(|candidate| &candidate.id == cell);
            let matches = stored.is_some_and(|stored| {
                run.revision == current
                    && stored.source == run.source
                    && stored.kind.is_executable()
                    && SqlRunSpec::from_cell(stored).as_ref() == self.run_sql.get(&id)
            });
            if !matches {
                if let Err(error) = self.branch.slot(&self.config, false) {
                    self.branch.report(error);
                }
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
        match self.branch.slot(&self.config, true) {
            Ok(false) => return,
            Ok(true) => (),
            Err(error) => {
                self.pending.pop_front();
                self.active = Some(id.clone());
                self.add_output(&id, error_output(&format!("Branch queue: {error:#}")));
                self.finish(&id, Outcome::Failed, PauseReason::RunFailed);
                return;
            }
        }
        self.pending.pop_front();
        self.active = Some(id.clone());
        let start = self
            .save_live_cell(&id)
            .and_then(|_| self.persist(Entry::Start { run: id.clone() }))
            .and_then(|_| self.start_run(&id));
        match start {
            Ok(()) => {
                self.runs.get_mut(&id).expect("active run").started = true;
                if self.runs[&id].cell.is_some() {
                    self.execution_count += 1;
                }
                self.run_started_at.insert(id.clone(), Instant::now());
                self.emit("run_started", Some(&id), None, None);
            }
            Err(error) => {
                self.add_output(&id, error_output(&format!("{error:#}")));
                self.finish(&id, Outcome::Failed, PauseReason::RunFailed);
            }
        }
    }

    fn history_state(&self) -> Result<PathBuf> {
        #[cfg(test)]
        return Ok(self.config.root.clone());
        #[cfg(not(test))]
        storage::state_dir()
    }

    fn execution_history(&self) -> Result<Option<executions::History>> {
        executions::History::open(&self.notebook, &self.history_state()?)
    }

    fn experiment_evidence(
        &self,
        notebook: &Path,
        references: Vec<ExperimentRef>,
        actor: &str,
    ) -> Response {
        if actor.starts_with("agent:") || self.config.path.as_deref() != Some(notebook) {
            return Err(Fault::conflict(
                "Experiment history belongs to this notebook.",
            ));
        }
        if !(1..=EXPERIMENT_EVIDENCE_BATCH).contains(&references.len())
            || references.iter().any(|reference| !reference.is_valid())
        {
            return Err(Fault::invalid("Invalid experiment references."));
        }
        let Some(notebook) =
            experiments::NotebookIdentity::new(notebook, &self.notebook, self.file_hash.as_deref())
        else {
            return Ok(Reply::ExperimentEvidence(Vec::new()));
        };
        let history = experiments::History::new(&self.history_state()?, &notebook);
        let mut evidence = Vec::new();
        for reference in references {
            match history.read(&reference) {
                Ok(Some(receipt)) => evidence.push(receipt),
                Ok(None) => {}
                Err(error) => eprintln!("Turbobook experiment history {}: {error:#}", reference.id),
            }
        }
        Ok(Reply::ExperimentEvidence(evidence))
    }

    fn untitled_backing_path_for(&self, notebook: &Notebook) -> Option<PathBuf> {
        let id = executions::history_id(notebook)?;
        Some(
            self.recovery_path
                .with_file_name(format!("untitled-{id}.tb")),
        )
    }

    fn save_live_cell(&mut self, id: &str) -> Result<()> {
        if self.runs[id].cell.is_some() {
            let actor = self.runs[id].actor.clone();
            self.ensure_notebook_saved(&actor).map_err(|error| {
                anyhow::anyhow!("save notebook before running: {}", error.message)
            })?;
        }
        Ok(())
    }

    fn ensure_notebook_saved(&mut self, actor: &str) -> Result<(), Fault> {
        if let Some(path) = self.config.path.as_ref() {
            if self.saved == self.revision
                && self.file_hash.is_some()
                && executions::history_id(&self.notebook).is_some()
            {
                let bytes = fs::read(path).context("read the saved notebook")?;
                if self.file_hash.as_deref() != Some(storage::digest(&bytes).as_str()) {
                    return Err(Fault::changed(
                        ErrorCause::FileChanged,
                        "notebook changed on disk. Reopen it before continuing",
                    ));
                }
            } else {
                self.save(self.revision, None, false, false, actor)?;
            }
        } else {
            let mut notebook = self.notebook.clone();
            executions::assign_id(&mut notebook);
            let path = self
                .untitled_backing_path_for(&notebook)
                .expect("assigned history ID");
            storage::write_notebook(&path, &mut notebook).context("save the private notebook")?;
            // Untitled notebooks stay unsaved in the UI so Save As can name them.
            self.checkpoint_required |= executions::history_id(&self.notebook).is_none();
            self.notebook = notebook;
        }
        Ok(())
    }

    fn record_live_start(&mut self, id: &str) -> Result<()> {
        let run = &self.runs[id];
        let cell_id = run
            .cell
            .as_ref()
            .context("cannot record execution without a cell")?;
        let cell = self
            .notebook
            .cells
            .iter()
            .find(|cell| &cell.id == cell_id)
            .context("cannot record execution of a missing cell")?;
        let history = self
            .execution_history()?
            .context("saved notebook has no execution history")?;
        let receipt = history.start(ExecutionRecord {
            runtime: Some(ExecutionRuntime {
                session: self.config.id.clone(),
                generation: self.worker_generation,
                backend: self.backend.clone(),
                python_version: self.python_version.clone(),
            }),
            summary: ExecutionSummary {
                id: id.into(),
                cell: cell_id.clone(),
                revision: run.revision.context("live run lacks a cell revision")?,
                actor: Actor {
                    id: run.actor.clone(),
                    kind: self.run_actor_kinds[id],
                },
                started_at_unix_ms: chrono::Utc::now().timestamp_millis(),
                outcome: Outcome::Unknown,
                duration_ms: None,
                output_count: 0,
            },
            kind: cell.kind,
            source: run.source.clone(),
            output_previews: Vec::new(),
            sql_connection: cell.sql_connection(),
            sql_into: cell.sql_into(),
        })?;
        self.active_execution = Some(receipt);
        Ok(())
    }

    fn ensure_worker(&mut self) -> Result<()> {
        if self.worker.is_none() {
            let worker = self
                .launch_worker(&self.backend.clone(), self.pending_colab_restart)
                .and_then(|worker| {
                    self.branch.restore(&worker)?;
                    Ok(worker)
                });
            self.branch.restore_status(worker.is_ok())?;
            let worker = worker?;
            self.branch.last = None;
            self.worker_generation += 1;
            self.pending_colab_restart = false;
            self.install_worker(worker);
        }
        Ok(())
    }

    fn ensure_python_verified(&mut self) -> Result<()> {
        if !self.python_verified {
            let (version, resolved) = client::resolve_python_with_version(
                self.config.explicit_python.as_deref(),
                &self.config.cwd,
            )?;
            self.config.python = resolved;
            self.python_version = Some(version);
            self.python_verified = true;
            let _ = self.persist_config();
        }
        Ok(())
    }

    fn spawn_worker_forwarder(&self, generation: u64, rx: Receiver<WorkerEvent>) {
        let commands = self.commands.clone();
        thread::spawn(move || {
            for event in rx {
                if commands.send(Message::Worker(generation, event)).is_err() {
                    break;
                }
            }
        });
    }

    fn launch_worker(
        &mut self,
        backend: &crate::colab::KernelBackend,
        restart: bool,
    ) -> Result<Worker> {
        self.ensure_python_verified()?;
        let (tx, rx) = mpsc::channel();
        let worker = Worker::launch(
            &self.config.python,
            &self.config.cwd,
            backend,
            restart,
            self.branch.child(),
            tx,
        )?;
        self.spawn_worker_forwarder(self.worker_generation + 1, rx);
        Ok(worker)
    }

    fn install_worker(&mut self, worker: Worker) {
        let info = worker.info();
        self.kernel_pid = Some(info.pid);
        self.kernel_rss_bytes = info.rss_bytes;
        if let Some(version) = &info.python_version {
            self.python_version = Some(version.clone());
        }
        if let (crate::colab::KernelBackend::Colab { kernel_id, .. }, Some(remote_kernel_id)) =
            (&mut self.backend, &info.kernel_id)
        {
            *kernel_id = Some(remote_kernel_id.clone());
        }
        self.worker = Some(worker);
    }

    fn start_run(&mut self, id: &str) -> Result<()> {
        let exploration = self.take_experiment(id);
        self.ensure_worker()?;
        if self.runs[id].cell.is_none() {
            let worker = self.worker.as_mut().context("No experiment worker")?;
            let source = &self.runs[id].source;
            if let Some(exploration) = exploration {
                return worker.execute_experiment(id, &exploration, source);
            }
            let names = self.guided.imports.remove(id).unwrap_or_default();
            return worker.execute_one_shot(id, source, &names);
        }
        let sql = if let Some(sql) = self.run_sql.get(id) {
            ensure!(
                self.worker.as_ref().expect("worker exists").info().extended,
                "SQL cell execution requires an updated Python worker runtime"
            );
            let config = self.resolve_sql_connection(sql.connection.as_deref())?;
            Some((
                config.worker_spec(self.backend.is_colab())?,
                sql.into.clone(),
            ))
        } else {
            None
        };
        self.record_live_start(id)?;
        let source = &self.runs[id].source;
        let worker = self.worker.as_mut().expect("worker exists");
        if let Some((spec, into)) = &sql {
            worker.execute_sql(id, source, Some(spec), into.as_deref())
        } else {
            worker.execute(id, source)
        }
    }

    fn take_experiment(&mut self, id: &str) -> Option<String> {
        let experiment = self.guided.experiments.remove(id)?;
        self.active_experiment = experiment.notebook;
        Some(experiment.exploration)
    }

    fn on_worker(&mut self, generation: u64, event: WorkerEvent) {
        if generation != self.worker_generation || self.worker.is_none() {
            return;
        }
        match event {
            WorkerEvent::Output { run, output } if self.active.as_deref() == Some(&run) => {
                self.add_output(&run, output)
            }
            WorkerEvent::Finished {
                run,
                outcome,
                rss_bytes,
            } if self.active.as_deref() == Some(&run) => {
                if let Some(rss) = rss_bytes {
                    self.kernel_rss_bytes = Some(rss);
                }
                self.stdin_prompt = None;
                if self.runs[&run].cell.is_some() {
                    self.vars_generation += 1;
                }
                self.finish(&run, outcome, PauseReason::RunFailed)
            }
            WorkerEvent::StdinRequest {
                run,
                prompt,
                password,
            } if self.active.as_deref() == Some(&run) => {
                self.stdin_prompt = Some(StdinPrompt {
                    run: run.clone(),
                    prompt,
                    password,
                });
                self.emit("stdin_requested", Some(&run), None, None);
            }
            WorkerEvent::Exploration {
                request_id,
                result,
                error,
            } => {
                self.guided.colab_kernel_requests.remove(&request_id);
                if let Some(pending) = self.pending_worker_rpcs.remove(&request_id) {
                    let creation = match pending.kind {
                        WorkerRpcKind::Exploration { creation } => creation,
                        _ => None,
                    };
                    let reply = match error {
                        Some(message) => {
                            if let Some(id) = creation {
                                self.guided.owners.remove(&id);
                            }
                            Reply::Error {
                                code: "exploration".into(),
                                message,
                                cause: None,
                            }
                        }
                        None if creation
                            .is_some_and(|id| !self.guided.owners.contains_key(&id)) =>
                        {
                            Reply::Error {
                                code: "canceled".into(),
                                message: "The Explore kernel closed before startup finished."
                                    .into(),
                                cause: None,
                            }
                        }
                        None => Reply::Exploration(result),
                    };
                    self.complete_worker_rpc(pending.recipient, reply);
                }
            }
            WorkerEvent::Variables {
                request_id,
                variables,
            } => {
                if let Some(pending) = self.pending_worker_rpcs.remove(&request_id) {
                    self.complete_worker_rpc(pending.recipient, Reply::Variables(variables));
                }
            }
            WorkerEvent::Completions { request_id, items } => {
                if let Some(pending) = self.pending_worker_rpcs.remove(&request_id) {
                    self.complete_worker_rpc(pending.recipient, Reply::Completions(items));
                }
            }
            WorkerEvent::Schema {
                request_id,
                tables,
                error,
            } => {
                if let Some(pending) = self.pending_worker_rpcs.remove(&request_id) {
                    let reply = match pending.kind {
                        WorkerRpcKind::IntrospectSchema { connection } => {
                            if let Some(message) = error {
                                Reply::Error {
                                    code: "invalid".into(),
                                    message,
                                    cause: None,
                                }
                            } else {
                                let cache =
                                    crate::connections::SchemaCache::new(connection, tables);
                                self.save_schema_cache(&cache);
                                Reply::Schema(cache)
                            }
                        }
                        _ => Reply::Error {
                            code: "invalid".into(),
                            message: "unexpected schema event".into(),
                            cause: None,
                        },
                    };
                    self.complete_worker_rpc(pending.recipient, reply);
                }
            }
            WorkerEvent::Checkpoint {
                request_id,
                result,
                error,
            } => {
                if let Some(pending) = self.pending_worker_rpcs.remove(&request_id) {
                    let reply = match pending.kind {
                        WorkerRpcKind::CheckpointCapture(capture) => {
                            self.finish_async_capture(*capture, result, error)
                        }
                        WorkerRpcKind::CheckpointDownload { checkpoint_id } => {
                            self.finish_async_download(&checkpoint_id, result, error)
                        }
                        WorkerRpcKind::CheckpointDelete { checkpoint_id } => {
                            self.finish_async_delete(&checkpoint_id, result, error)
                        }
                        _ => Reply::Error {
                            code: "invalid".into(),
                            message: "unexpected checkpoint event".into(),
                            cause: None,
                        },
                    };
                    self.complete_worker_rpc(pending.recipient, reply);
                }
            }
            WorkerEvent::Disconnected(message) => {
                let lost_experiments = std::mem::take(&mut self.guided.experiments);
                let lost_imports = std::mem::take(&mut self.guided.imports);
                self.branch.last = None;
                self.guided = AgentState::default();
                self.worker = None;
                self.kernel_pid = None;
                self.kernel_rss_bytes = None;
                self.stdin_prompt = None;
                self.vars_generation += 1;
                self.fail_pending_worker_rpcs();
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
                let mut canceled = Vec::new();
                self.pending.retain(|id| {
                    if lost_experiments.contains_key(id) {
                        canceled.push((
                            id.clone(),
                            "Python worker disconnected before this exploration experiment started; the exploration state was lost.",
                        ));
                        false
                    } else if lost_imports.contains_key(id) {
                        canceled.push((
                            id.clone(),
                            "Python worker disconnected before this imported evaluation started; the imported variable bindings were lost.",
                        ));
                        false
                    } else {
                        true
                    }
                });
                for (id, reason) in canceled {
                    if let Some(run) = self.runs.get_mut(&id) {
                        run.outputs.push(error_output(reason));
                        run.outcome = Some(Outcome::Canceled);
                    }
                    self.emit("run_canceled", Some(&id), None, None);
                }
                self.prune_runs(None);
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
        self.finish_run(id, outcome, reason, true);
    }

    fn finish_run(&mut self, id: &str, outcome: Outcome, reason: PauseReason, allow_pause: bool) {
        let duration_ms = self
            .run_started_at
            .remove(id)
            .map(|started| started.elapsed().as_millis().min(u64::MAX as u128) as u64);
        let experiment = self.active_experiment.take();
        let experiment_state = experiment.as_ref().map(|_| self.history_state());
        let run = self.runs.get_mut(id).expect("active run");
        run.outcome = Some(outcome);
        run.duration_ms = duration_ms;
        let record_error = self
            .active_execution
            .take()
            .and_then(|execution| execution.finish(outcome, duration_ms, &run.outputs).err());
        let experiment_error = experiment
            .zip(experiment_state)
            .and_then(|(notebook, state)| {
                state
                    .and_then(|state| {
                        experiments::History::new(&state, &notebook).save(&self.config.id, run)
                    })
                    .err()
            });
        if outcome == Outcome::Succeeded
            && run.started
            && run.cell.is_some()
            && let Some(analytics) = &self.analytics
        {
            analytics.cell_succeeded();
        }
        self.active = None;
        let updated_cell = self
            .notebook
            .cells
            .iter_mut()
            .enumerate()
            .find(|(_, cell)| {
                run.started && Some(&cell.id) == run.cell.as_ref() && cell.kind.is_executable()
            });
        let cell_index = updated_cell.map(|(index, cell)| {
            cell.outputs.clone_from(&run.outputs);
            cell.meta.insert(
                "exec_count".into(),
                Value::from(self.execution_count as u64),
            );
            if let Some(ms) = duration_ms {
                cell.meta.insert("exec_ms".into(), Value::from(ms));
            } else {
                cell.meta.remove("exec_ms");
            }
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
        if let Some(error) = record_error {
            self.add_output(id, error_output(&format!("execution history: {error:#}")));
        }
        if let Some(error) = experiment_error {
            self.add_output(id, error_output(&format!("experiment history: {error:#}")));
        }
        if let Err(error) = self.branch_finished(id, outcome) {
            self.branch.report(&error.message);
            self.emit(
                "checkpoint_failed",
                Some(id),
                None,
                Some(error_output(&error.message)),
            );
        }
        if let Err(error) = self.branch.slot(&self.config, false) {
            self.branch.report(error);
        }
        let should_pause =
            allow_pause && (matches!(reason, PauseReason::WorkerLost) || !self.pending.is_empty());
        let will_pause = outcome != Outcome::Succeeded && should_pause;
        if will_pause {
            self.pause = Some(Pause {
                id: new_id(),
                run: id.into(),
                reason,
                submitted_revision: None,
                current_revision: None,
            });
        }
        let cell = cell_index.map(|index| self.cell_upsert(index));
        self.record_event("run_finished", Some(id), None, None, cell, None);
        if will_pause {
            self.emit("queue_paused", Some(id), None, None);
        }
        self.prune_runs(Some(id));
    }

    fn prune_runs(&mut self, keep: Option<&str>) {
        self.prune_runs_with(MAX_COMPLETED_RUNS, MAX_COMPLETED_RUN_BYTES, keep);
    }

    fn prune_runs_with(&mut self, max_runs: usize, max_bytes: usize, keep: Option<&str>) {
        let mut completed_count = 0usize;
        let mut completed_bytes = 0usize;
        for id in &self.order {
            if let Some(run) = self.runs.get(id)
                && run.outcome.is_some()
            {
                completed_count += 1;
                completed_bytes += run_bytes(run);
            }
        }
        if completed_count <= max_runs && (completed_count <= 1 || completed_bytes <= max_bytes) {
            return;
        }
        let pause_run = self.pause.as_ref().map(|pause| pause.run.as_str());
        let mut evicted = HashSet::new();
        for id in &self.order {
            if completed_count <= max_runs && (completed_count <= 1 || completed_bytes <= max_bytes)
            {
                break;
            }
            let Some(run) = self.runs.get(id) else {
                continue;
            };
            if run.outcome.is_none()
                || keep == Some(id.as_str())
                || pause_run == Some(id.as_str())
                || self.active.as_deref() == Some(id.as_str())
                || self.unknown_runs.iter().any(|unknown| unknown == id)
            {
                continue;
            }
            completed_count -= 1;
            completed_bytes = completed_bytes.saturating_sub(run_bytes(run));
            evicted.insert(id.clone());
        }
        if evicted.is_empty() {
            return;
        }
        self.order.retain(|id| !evicted.contains(id));
        for id in &evicted {
            self.runs.remove(id);
            self.run_actor_kinds.remove(id);
            self.run_started_at.remove(id);
            self.run_sql.remove(id);
            self.kept.remove(id);
        }
        self.requests
            .retain(|_, (_, run_id)| !evicted.contains(run_id));
        self.batch_requests
            .retain(|_, (_, ids)| ids.iter().all(|id| !evicted.contains(id)));
    }

    fn save(
        &mut self,
        revision: u64,
        path: Option<&Path>,
        overwrite: bool,
        strip_outputs: bool,
        actor: &str,
    ) -> Response {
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
        if changed_path && self.branch.private_path(&path) {
            return Err(Fault::conflict(
                "Choose a destination outside private branch storage.",
            ));
        }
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
        if changed_path && hash.is_some() && !overwrite {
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
        let private_backing = if self.config.path.is_none() {
            self.untitled_backing_path_for(&self.notebook)
        } else {
            None
        };
        let mut updated = self.notebook.clone();
        executions::assign_id(&mut updated);
        if strip_outputs {
            for cell in &mut updated.cells {
                cell.clear_result();
            }
        }
        let bytes = storage::notebook_bytes_for_path(&path, &mut updated)?;
        let written_hash = storage::digest(&bytes);
        let mut record = self.recovery_record();
        record.path = Some(path.clone());
        record.base_hash = hash;
        record.next_hash = Some(written_hash.clone());
        record.notebook = updated.clone();
        if strip_outputs {
            record.notebook.cells.clone_from(&self.notebook.cells);
        }
        // Commit the private history before making its corresponding notebook bytes visible.
        if !changed_path
            && executions::history_id(&self.notebook).is_none()
            && let Some(source_hash) = self.file_hash.as_deref()
            && let Some(identity) = experiments::NotebookIdentity::new(&path, &updated, None)
            && let Err(error) = self.history_state().and_then(|state| {
                experiments::History::new(&state, &identity).record_first_save(source_hash)
            })
        {
            eprintln!("Turbobook experiment history first save: {error:#}");
        }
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
        if strip_outputs {
            for key in ["created", "modified", storage::EXECUTION_HISTORY_KEY] {
                if let Some(val) = updated.metadata.get(key) {
                    self.notebook.metadata.insert(key.into(), val.clone());
                }
            }
        } else {
            self.notebook = updated;
        }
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
            if let Err(error) = self.branch.moved(&path) {
                self.branch.report(error);
            }
            if let Some(path) = private_backing {
                let _ = storage::remove(&path);
            }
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
        if !self.branch.child() {
            let _ = storage::add_recent(&path);
        }
        self.drive = crate::drive::status_for_path(&path, false);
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
            self.unknown_runs.clear();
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
            edits: self.edits.records.iter().cloned().collect(),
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
            "run_output"
                | "interrupt_requested"
                | "recovery_error"
                | crate::branches::CATALOG_CHANGED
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
        self.edits.prune();
        let change = match kind {
            CellMutation::Delete => {
                self.cell_output_generations.remove(cell);
                CellChange::Delete { id: cell.into() }
            }
            CellMutation::Add | CellMutation::Edit | CellMutation::KeepScratch => {
                self.cell_upsert(index)
            }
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

fn output_bytes(output: &Output) -> usize {
    output.kind.len()
        + output.name.as_ref().map_or(0, String::len)
        + output.text.as_ref().map_or(0, String::len)
        + output
            .data
            .iter()
            .map(|(k, v)| k.len() + v.len())
            .sum::<usize>()
        + output.ename.as_ref().map_or(0, String::len)
        + output.evalue.as_ref().map_or(0, String::len)
        + output.traceback.iter().map(String::len).sum::<usize>()
        + 64
}

fn run_bytes(run: &Run) -> usize {
    run.id.len()
        + run.cell.as_ref().map_or(0, String::len)
        + run.source.len()
        + run.actor.len()
        + run.outputs.iter().map(output_bytes).sum::<usize>()
        + 128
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
        if !cell.kind.is_executable() {
            continue;
        }
        let id = new_id();
        if cell.kind == CellKind::Sql {
            ensure!(
                worker.info().extended,
                "SQL cell verification requires an updated Python worker runtime"
            );
            let config =
                crate::connections::resolve_connection_config(cell.sql_connection().as_deref())?;
            let spec = config.resolve_runtime_spec()?;
            worker.execute_sql(&id, &cell.source, Some(&spec), cell.sql_into().as_deref())?;
        } else {
            worker.execute(&id, &cell.source)?;
        }
        let mut outputs = Vec::new();
        let outcome = loop {
            match receiver.recv().context("verification worker ended")? {
                WorkerEvent::Output { run, output } if run == id => outputs.push(output),
                WorkerEvent::StdinRequest { run, .. } if run == id => {
                    let _ = worker.stdin_eof(&id);
                }
                WorkerEvent::Finished { run, outcome, .. } if run == id => break outcome,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_session(root: &Path) -> Session {
        let (tx, _rx) = mpsc::channel();
        dummy_session_with(root, None, tx)
    }

    fn dummy_session_with(root: &Path, path: Option<PathBuf>, tx: Sender<Message>) -> Session {
        let config = Config {
            id: "0123456789abcdef0123456789abcdef".into(),
            root: root.to_path_buf(),
            path,
            lifetime: Lifetime::Headless,
            explicit_python: None,
            python: PathBuf::new(),
            cwd: root.to_path_buf(),
        };
        let mut session = Session::load(config, tx).expect("load dummy session");
        session.recovery_path = root.join("recovery.json");
        session
    }

    #[test]
    fn explore_history_reopens_the_original_notebook_across_runtime_sessions() {
        use crate::guided::{Action, Decision, Mode, Policy, Submission};
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("training.ipynb");
        let mut notebook = Notebook::default();
        executions::assign_id(&mut notebook);
        storage::write_notebook(&path, &mut notebook).unwrap();
        let before = fs::read(&path).unwrap();
        let open = |root: &Path, notebook_path: &Path| {
            let (tx, _rx) = mpsc::channel();
            dummy_session_with(root, Some(notebook_path.to_owned()), tx)
        };

        let actor = "agent:training@codex";
        let exploration = new_id();
        let output = Output {
            kind: "display_data".into(),
            data: [
                (
                    "application/vnd.turbobook.chart+json".into(),
                    "chart".into(),
                ),
                ("image/png".into(), "png".into()),
            ]
            .into(),
            ..Output::default()
        };
        let mut colab = open(dir.path(), &path);
        colab.backend = crate::colab::KernelBackend::Colab {
            runtime_name: "training".into(),
            variant: String::new(),
            accelerator: "T4".into(),
            shape: String::new(),
            label: String::new(),
            kernel_id: None,
        };
        colab
            .guided
            .owners
            .insert(exploration.clone(), actor.into());
        let Reply::Review(review) = colab
            .submit_review(
                Submission {
                    turn: "training".into(),
                    request_id: "plot".into(),
                    policy: Policy {
                        mode: Mode::Explore,
                        explore_turbo: false,
                        live_turbo: false,
                    },
                    anchor: None,
                    action: Action::Experiment {
                        exploration: exploration.clone(),
                        source: "plt.show()".into(),
                    },
                },
                actor,
            )
            .unwrap()
        else {
            panic!("expected Explore review");
        };
        let Reply::Review(approved) = colab
            .resolve_review(&review.id, Decision::Allow, "cli")
            .unwrap()
        else {
            panic!("expected approved Explore review");
        };
        let reference = ExperimentRef {
            id: approved.runs[0].clone(),
            actor: actor.into(),
            session: colab.config.id.clone(),
        };
        let read = |session: &mut Session, notebook: &Path, references: Vec<ExperimentRef>| {
            session.request(
                Request::ExperimentEvidence {
                    notebook: notebook.to_owned(),
                    references,
                },
                "cli",
            )
        };
        assert_eq!(
            read(&mut colab, &path, vec![reference.clone()]).unwrap(),
            Reply::ExperimentEvidence(vec![])
        );
        colab.active = colab.pending.pop_front();
        assert_eq!(colab.take_experiment(&reference.id), Some(exploration));
        let run = colab.runs.get_mut(&reference.id).unwrap();
        run.started = true;
        run.outputs.push(output);
        colab
            .run_started_at
            .insert(reference.id.clone(), Instant::now());
        colab.finish(&reference.id, Outcome::Succeeded, PauseReason::RunFailed);
        let expected = Reply::ExperimentEvidence(vec![ExperimentEvidence {
            session: reference.session.clone(),
            run: colab.runs[&reference.id].clone(),
        }]);
        assert_eq!(
            read(&mut colab, &path, vec![reference.clone()]).unwrap(),
            expected
        );
        drop(colab);

        let key = storage::digest(path.as_os_str().as_encoded_bytes());
        let receipt = dir
            .path()
            .join("experiments")
            .join(key)
            .join(format!("{}.json", reference.id));
        assert_eq!(
            receipt.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read(&path).unwrap(), before);

        let mut local = open(dir.path(), &path);
        local.config.id = new_id();
        assert!(!local.backend.is_colab());
        let wrong_actor = ExperimentRef {
            actor: "agent:other@codex".into(),
            ..reference.clone()
        };
        let wrong_session = ExperimentRef {
            session: new_id(),
            ..reference.clone()
        };
        assert_eq!(
            read(
                &mut local,
                &path,
                vec![wrong_actor, reference.clone(), wrong_session]
            )
            .unwrap(),
            expected
        );
        assert!(local.worker.is_none());
        assert!(local.runs.is_empty());
        assert!(local.notebook.cells.is_empty());
        assert_eq!(local.revision, 1);

        let copied = dir.path().join("copy.ipynb");
        fs::copy(&path, &copied).unwrap();
        let mut other = open(dir.path(), &copied);
        assert!(read(&mut other, &path, vec![reference.clone()]).is_err());
        assert_eq!(
            read(&mut other, &copied, vec![reference.clone()]).unwrap(),
            Reply::ExperimentEvidence(vec![])
        );
        let separate = tempfile::tempdir().unwrap();
        let mut other_profile = open(separate.path(), &path);
        assert_eq!(
            read(&mut other_profile, &path, vec![reference.clone()]).unwrap(),
            Reply::ExperimentEvidence(vec![])
        );
        assert!(!separate.path().join("experiments").exists());

        let mut replacement = Notebook::default();
        executions::assign_id(&mut replacement);
        storage::write_notebook(&path, &mut replacement).unwrap();
        let mut replaced = open(dir.path(), &path);
        assert_eq!(
            read(&mut replaced, &path, vec![reference.clone()]).unwrap(),
            Reply::ExperimentEvidence(vec![])
        );
        fs::write(&receipt, b"invalid JSON").unwrap();
        assert_eq!(
            read(&mut local, &path, vec![reference.clone()]).unwrap(),
            Reply::ExperimentEvidence(vec![])
        );
        fs::remove_file(&receipt).unwrap();
        assert_eq!(
            read(&mut local, &path, vec![reference]).unwrap(),
            Reply::ExperimentEvidence(vec![])
        );
    }

    #[test]
    fn first_notebook_save_keeps_explore_receipts_from_the_verified_source_hash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("training.ipynb");
        storage::write_notebook(&path, &mut Notebook::default()).unwrap();
        let open = || {
            let (tx, _rx) = mpsc::channel();
            dummy_session_with(dir.path(), Some(path.clone()), tx)
        };
        let mut session = open();
        assert!(executions::history_id(&session.notebook).is_none());
        let reference = ExperimentRef {
            id: new_id(),
            session: session.config.id.clone(),
            actor: "agent:training@codex".into(),
        };
        let run = Run {
            id: reference.id.clone(),
            cell: None,
            revision: None,
            source: "1 + 1".into(),
            actor: reference.actor.clone(),
            started: true,
            outcome: Some(Outcome::Succeeded),
            outputs: Vec::new(),
            duration_ms: Some(5),
        };
        let identity = experiments::NotebookIdentity::new(
            &path,
            &session.notebook,
            session.file_hash.as_deref(),
        )
        .unwrap();
        session
            .save(session.revision, None, false, false, "cli")
            .unwrap();
        assert!(executions::history_id(&session.notebook).is_some());
        // The Explore run may finish after Save assigned the execution history ID.
        experiments::History::new(dir.path(), &identity)
            .save(&reference.session, &run)
            .unwrap();
        drop(session);

        let command = Request::ExperimentEvidence {
            notebook: path.clone(),
            references: vec![reference.clone()],
        };
        let mut reopened = open();
        reopened.config.id = new_id();
        assert_eq!(
            reopened.request(command.clone(), "cli").unwrap(),
            Reply::ExperimentEvidence(vec![ExperimentEvidence {
                session: reference.session,
                run,
            }])
        );

        let mut replacement = Notebook::default();
        executions::assign_id(&mut replacement);
        storage::write_notebook(&path, &mut replacement).unwrap();
        assert_eq!(
            open().request(command, "cli").unwrap(),
            Reply::ExperimentEvidence(vec![])
        );
    }

    #[test]
    fn analytics_counts_only_successful_notebook_cells() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());
        let (analytics, events) = crate::analytics::test_event_queue();
        session.analytics = Some(analytics);
        let cell = session.insert_kind(CellKind::Code, "1".into(), 0);

        for (notebook_cell, outcome) in [
            (true, Outcome::Succeeded),
            (true, Outcome::Failed),
            (true, Outcome::Canceled),
            (false, Outcome::Succeeded),
            (true, Outcome::Succeeded),
        ] {
            let run = session.enqueue(
                notebook_cell.then(|| cell.id.clone()),
                notebook_cell.then_some(cell.revision),
                cell.source.clone(),
                "cli",
            );
            session.active = session.pending.pop_front();
            session.runs.get_mut(&run.id).expect("queued run").started = true;
            session.finish(&run.id, outcome, PauseReason::RunFailed);
        }

        drop(session);
        assert_eq!(
            Value::Array(events.collect()),
            serde_json::json!([
                "turbobook_session_started",
                "turbobook_cell_succeeded",
                "turbobook_cell_succeeded",
            ])
        );
    }

    fn insert_completed_run(session: &mut Session, id: &str, payload: &str) {
        let run = Run {
            id: id.into(),
            cell: None,
            revision: None,
            source: "1".into(),
            actor: "cli".into(),
            started: true,
            outcome: Some(Outcome::Succeeded),
            outputs: vec![Output {
                kind: "stdout".into(),
                name: Some("stdout".into()),
                text: Some(payload.into()),
                ..Default::default()
            }],
            duration_ms: Some(1),
        };
        session.runs.insert(id.into(), run);
        session.run_actor_kinds.insert(id.into(), ActorKind::Cli);
        session.order.push(id.into());
        session.requests.insert(
            format!("req-{id}"),
            (
                Request::Eval {
                    source: "1".into(),
                    request_id: format!("req-{id}"),
                },
                id.into(),
            ),
        );
    }

    #[test]
    fn bounded_map_evicts_oldest_entries_fifo() {
        let mut map = BoundedMap::new(3);
        map.insert("a".into(), 1);
        map.insert("b".into(), 2);
        map.insert("c".into(), 3);
        map.insert("d".into(), 4);
        assert!(map.get("a").is_none());
        assert_eq!(map.get("b"), Some(&2));
        assert_eq!(map.get("c"), Some(&3));
        assert_eq!(map.get("d"), Some(&4));
    }

    #[test]
    fn prune_runs_evicts_oldest_completed_and_protects_paused_unknown_and_active() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());
        for i in 0..6 {
            insert_completed_run(&mut session, &format!("r{i}"), "ok");
        }
        session.pause = Some(Pause {
            id: "p1".into(),
            run: "r0".into(),
            reason: PauseReason::RunFailed,
            submitted_revision: None,
            current_revision: None,
        });
        session.unknown_runs.push("r1".into());

        // Cap to 3 completed runs: r0 (paused) and r1 (unknown) must stay,
        // r2..r4 are evicted oldest-first until 3 completed runs remain (r0, r1, r5).
        session.prune_runs_with(3, MAX_COMPLETED_RUN_BYTES, Some("r5"));
        assert!(session.runs.contains_key("r0"));
        assert!(session.runs.contains_key("r1"));
        assert!(!session.runs.contains_key("r2"));
        assert!(!session.runs.contains_key("r3"));
        assert!(!session.runs.contains_key("r4"));
        assert!(session.runs.contains_key("r5"));
        assert!(!session.requests.contains_key("req-r2"));
        assert!(session.requests.contains_key("req-r5"));

        // Byte cap keeps newest run even if it exceeds the cap alone.
        insert_completed_run(&mut session, "r6", &"x".repeat(4096));
        session.pause = None;
        session.unknown_runs.clear();
        session.prune_runs_with(10, 512, Some("r6"));
        assert_eq!(session.order, vec!["r6"]);
        assert!(session.runs.contains_key("r6"));
    }

    #[test]
    fn split_and_merge_cells_handle_utf8_boundaries_newlines_and_revisions() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());

        let Reply::Cell(added) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "a = 1\nb = 2".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!("expected Cell");
        };

        // Wrong expected revision rejected
        let err = session
            .request(
                Request::SplitCell {
                    id: added.id.clone(),
                    offset: 5,
                    expected_revision: Some(99),
                },
                "cli",
            )
            .expect_err("revision conflict");
        assert_eq!(err.cause, Some(ErrorCause::CellChanged));

        // Out of range offset rejected
        let err = session
            .request(
                Request::SplitCell {
                    id: added.id.clone(),
                    offset: 100,
                    expected_revision: Some(1),
                },
                "cli",
            )
            .expect_err("offset out of range");
        assert_eq!(err.code, "invalid");

        // Split right at newline cleanly divides into "a = 1" and "b = 2"
        let Reply::Cell(lower) = session
            .request(
                Request::SplitCell {
                    id: added.id.clone(),
                    offset: 5,
                    expected_revision: Some(1),
                },
                "cli",
            )
            .unwrap()
        else {
            panic!("expected lower Cell");
        };
        assert_eq!(session.notebook.cells.len(), 2);
        assert_eq!(session.notebook.cells[0].id, added.id);
        assert_eq!(session.notebook.cells[0].source, "a = 1");
        assert_eq!(session.notebook.cells[1].id, lower.id);
        assert_eq!(session.notebook.cells[1].source, "b = 2");

        // MergeCells joins them back with '\n'
        let Reply::Cell(merged) = session
            .request(
                Request::MergeCells {
                    id: added.id.clone(),
                    expected_revision: Some(2),
                },
                "cli",
            )
            .unwrap()
        else {
            panic!("expected merged Cell");
        };
        assert_eq!(session.notebook.cells.len(), 1);
        assert_eq!(merged.source, "a = 1\nb = 2");
        assert_eq!(merged.revision, 3);

        // Merging the last cell fails cleanly
        let err = session
            .request(
                Request::MergeCells {
                    id: added.id.clone(),
                    expected_revision: None,
                },
                "cli",
            )
            .expect_err("cannot merge last cell");
        assert_eq!(err.code, "invalid");

        // Mid-UTF-8-character offset snaps to a valid boundary without panicking
        let Reply::Cell(utf8) = session
            .request(
                Request::Add {
                    kind: CellKind::Markdown,
                    source: "héllo".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!("expected utf8 Cell");
        };
        let Reply::Cell(utf8_lower) = session
            .request(
                Request::SplitCell {
                    id: utf8.id.clone(),
                    offset: 2, // inside 'é' (bytes 1..3)
                    expected_revision: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!("expected lower utf8 Cell");
        };
        assert_eq!(session.notebook.cells[1].source, "h");
        assert_eq!(utf8_lower.source, "éllo");
    }

    #[test]
    fn changing_sql_execution_options_invalidates_a_queued_cell() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());
        let cell = session.insert_kind(CellKind::Sql, "SELECT 1".into(), 0);
        let run = session.enqueue(
            Some(cell.id.clone()),
            Some(cell.revision),
            cell.source,
            "cli",
        );
        session
            .request(
                Request::SetSqlMeta {
                    id: cell.id,
                    connection: Some("new-connection".into()),
                    into: Some("result".into()),
                },
                "cli",
            )
            .unwrap();

        session.advance();

        let pause = session.current_pause().expect("queue needs review");
        assert_eq!(pause.run, run.id);
        assert_eq!(pause.reason, PauseReason::SourceChanged);
        assert_eq!(pause.current_revision, Some(cell.revision + 1));
        assert!(session.active.is_none());
        assert!(!session.runs[&run.id].started);
    }

    #[test]
    fn set_cell_collapsed_and_sql_meta_update_snapshot_and_storage() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());
        let Reply::Cell(sql) = session
            .request(
                Request::Add {
                    kind: CellKind::Sql,
                    source: "SELECT 1".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!("expected sql Cell");
        };
        assert!(!sql.collapsed);
        assert!(!sql.output_collapsed);
        assert_eq!(sql.sql_connection, None);
        assert_eq!(sql.sql_into, None);

        let Reply::Cell(updated) = session
            .request(
                Request::SetCellCollapsed {
                    id: sql.id.clone(),
                    collapsed: Some(true),
                    output_collapsed: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!("expected updated Cell");
        };
        assert!(updated.collapsed);
        assert!(!updated.output_collapsed);

        let Reply::Cell(updated) = session
            .request(
                Request::SetCellCollapsed {
                    id: sql.id.clone(),
                    collapsed: None,
                    output_collapsed: Some(true),
                },
                "cli",
            )
            .unwrap()
        else {
            panic!("expected updated Cell");
        };
        assert!(updated.collapsed);
        assert!(updated.output_collapsed);

        let Reply::Cell(with_sql) = session
            .request(
                Request::SetSqlMeta {
                    id: sql.id.clone(),
                    connection: Some("analytics".into()),
                    into: Some("df_out".into()),
                },
                "cli",
            )
            .unwrap()
        else {
            panic!("expected sql meta Cell");
        };
        assert_eq!(with_sql.sql_connection.as_deref(), Some("analytics"));
        assert_eq!(with_sql.sql_into.as_deref(), Some("df_out"));

        // Clearing SQL meta works cleanly
        let Reply::Cell(cleared) = session
            .request(
                Request::SetSqlMeta {
                    id: sql.id,
                    connection: None,
                    into: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!("expected cleared Cell");
        };
        assert_eq!(cleared.sql_connection, None);
        assert_eq!(cleared.sql_into, None);
    }

    #[test]
    fn block_edits_reject_stale_ranges_and_undo_as_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());
        for (i, s) in ["one", "two", "three"].into_iter().enumerate() {
            session.insert_kind(CellKind::Code, s.into(), i);
        }
        let all = session.structure_key();
        let selected = all[..2].to_vec();
        let edit = |cells: Vec<(String, u64)>, operation| Request::CellBlock { cells, operation };
        assert!(
            session
                .request(
                    edit(vec![all[0].clone(), all[2].clone()], BlockAction::Delete),
                    "mac"
                )
                .is_err()
        );
        assert_eq!(session.structure_key(), all);
        session
            .request(
                edit(selected.clone(), BlockAction::Move { down: true }),
                "mac",
            )
            .unwrap();
        assert_eq!(&session.structure_key()[1..], &selected);
        let undo = edit(vec![], BlockAction::Undo);
        assert!(session.request(undo.clone(), "other").is_err());
        session.request(undo.clone(), "mac").unwrap();
        assert_eq!(session.structure_key(), all);
        session
            .request(edit(selected.clone(), BlockAction::Delete), "mac")
            .unwrap();
        assert_eq!(session.structure_key(), all[2..]);
        session.request(undo.clone(), "mac").unwrap();
        assert_eq!(session.structure_key(), all);
        session
            .request(
                edit(
                    selected.clone(),
                    BlockAction::Paste {
                        above: false,
                        cells: vec![
                            (CellKind::Markdown, "note".into()),
                            (CellKind::Code, "new".into()),
                        ],
                    },
                ),
                "mac",
            )
            .unwrap();
        assert_eq!(session.notebook.cells[2].source, "note");
        assert_eq!(session.notebook.cells[3].source, "new");
        session.request(undo, "mac").unwrap();
        assert_eq!(session.structure_key(), all);
        session
            .request(
                edit(selected.clone(), BlockAction::Convert { to: CellKind::Sql }),
                "mac",
            )
            .unwrap();
        assert!(
            session
                .request(edit(selected, BlockAction::Delete), "mac")
                .is_err()
        );
        assert_eq!(session.notebook.cells.len(), 3);
    }

    #[test]
    fn selected_runs_preserve_order_skip_markdown_and_deduplicate() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());
        for (i, kind) in [
            CellKind::Code,
            CellKind::Markdown,
            CellKind::Code,
            CellKind::Code,
        ]
        .into_iter()
        .enumerate()
        {
            session.insert_kind(kind, format!("x = {i}"), i);
        }
        let selection = Request::CellBlock {
            cells: session.structure_key()[..3].to_vec(),
            operation: BlockAction::Run {
                request_id: "block-test".into(),
            },
        };
        let first = session.request(selection.clone(), "mac").unwrap();
        assert_eq!(first, session.request(selection, "mac").unwrap());
        let Reply::Runs(runs) = first else {
            panic!("expected queued runs")
        };
        assert_eq!(
            runs.iter().map(|r| r.source.as_str()).collect::<Vec<_>>(),
            ["x = 0", "x = 2"]
        );
        assert!(
            runs.iter()
                .all(|r| r.cell.is_some() && r.revision == Some(1))
        );
    }

    #[test]
    fn undo_and_redo_structure_cover_all_ops_and_bound_ring_to_50() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());

        // Empty undo/redo reject cleanly
        assert!(session.request(Request::UndoStructure, "cli").is_err());
        assert!(session.request(Request::RedoStructure, "cli").is_err());

        // 1. Add
        let Reply::Cell(c1) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "first\nsecond".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        // 2. Split
        let Reply::Cell(c2) = session
            .request(
                Request::SplitCell {
                    id: c1.id.clone(),
                    offset: 5,
                    expected_revision: Some(1),
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(session.notebook.cells.len(), 2);
        // 3. Move
        session
            .request(
                Request::MoveCell {
                    cell: c2.id.clone(),
                    revision: 1,
                    target: MoveTarget::Up,
                },
                "cli",
            )
            .unwrap();
        assert_eq!(session.notebook.cells[0].id, c2.id);
        // 4. Duplicate
        let Reply::Cell(c3) = session
            .request(
                Request::DuplicateCell {
                    cell: c2.id.clone(),
                    revision: 1,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(session.notebook.cells.len(), 3);
        // 5. SetKind
        session
            .request(
                Request::SetCellKind {
                    cell: c3.id.clone(),
                    revision: 1,
                    kind: CellKind::Sql,
                },
                "cli",
            )
            .unwrap();
        assert_eq!(session.notebook.cells[1].kind, CellKind::Sql);
        // 6. Merge
        session
            .request(
                Request::MergeCells {
                    id: c2.id.clone(),
                    expected_revision: Some(1),
                },
                "cli",
            )
            .unwrap();
        assert_eq!(session.notebook.cells.len(), 2);
        // 7. Delete
        session
            .request(
                Request::Delete {
                    cell: c2.id.clone(),
                    revision: 2,
                },
                "cli",
            )
            .unwrap();
        assert_eq!(session.notebook.cells.len(), 1);

        // Walk all 7 structural operations back with UndoStructure
        let Reply::Snapshot(s) = session.request(Request::UndoStructure, "cli").unwrap() else {
            panic!();
        };
        assert_eq!(s.cells.len(), 2); // undid Delete
        let Reply::Snapshot(s) = session.request(Request::UndoStructure, "cli").unwrap() else {
            panic!();
        };
        assert_eq!(s.cells.len(), 3); // undid Merge
        assert_eq!(s.cells[1].kind, CellKind::Sql);
        let Reply::Snapshot(s) = session.request(Request::UndoStructure, "cli").unwrap() else {
            panic!();
        };
        assert_eq!(s.cells[1].kind, CellKind::Code); // undid SetKind
        let Reply::Snapshot(s) = session.request(Request::UndoStructure, "cli").unwrap() else {
            panic!();
        };
        assert_eq!(s.cells.len(), 2); // undid Duplicate
        assert_eq!(s.cells[0].id, c2.id);
        let Reply::Snapshot(s) = session.request(Request::UndoStructure, "cli").unwrap() else {
            panic!();
        };
        assert_eq!(s.cells[0].id, c1.id); // undid Move
        let Reply::Snapshot(s) = session.request(Request::UndoStructure, "cli").unwrap() else {
            panic!();
        };
        assert_eq!(s.cells.len(), 1); // undid Split
        assert_eq!(s.cells[0].source, "first\nsecond");
        let Reply::Snapshot(s) = session.request(Request::UndoStructure, "cli").unwrap() else {
            panic!();
        };
        assert!(s.cells.is_empty()); // undid Add

        // Redo restores forward
        let Reply::Snapshot(s) = session.request(Request::RedoStructure, "cli").unwrap() else {
            panic!();
        };
        assert_eq!(s.cells.len(), 1);
        assert_eq!(s.cells[0].source, "first\nsecond");

        // Any new structural mutation clears the redo stack
        session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "branch".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap();
        assert!(session.request(Request::RedoStructure, "cli").is_err());

        // Ring cap: 55 adds -> at most 50 undo steps retained
        let mut fresh = dummy_session(dir.path());
        for i in 0..55 {
            fresh
                .request(
                    Request::Add {
                        kind: CellKind::Code,
                        source: format!("x = {i}"),
                        index: None,
                        run: None,
                    },
                    "cli",
                )
                .unwrap();
        }
        assert_eq!(fresh.undo_stack.len(), MAX_STRUCTURE_UNDO);
        for _ in 0..MAX_STRUCTURE_UNDO {
            fresh.request(Request::UndoStructure, "cli").unwrap();
        }
        assert_eq!(fresh.notebook.cells.len(), 5);
        assert!(fresh.request(Request::UndoStructure, "cli").is_err());
    }

    #[test]
    fn save_with_strip_outputs_cleans_disk_file_without_mutating_live_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let tb_path = dir.path().join("clean_test.tb");
        let ipynb_path = dir.path().join("clean_test.ipynb");
        let mut session = dummy_session(dir.path());
        session.config.path = Some(tb_path.clone());

        let Reply::Cell(added) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "x = 42\nx".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        // Simulate captured outputs and execution metadata on the live cell.
        session.notebook.cells[0].outputs.push(Output {
            kind: "execute_result".into(),
            text: Some("42".into()),
            data: BTreeMap::from([("text/plain".into(), "42".into())]),
            ..Default::default()
        });
        session.notebook.cells[0]
            .meta
            .insert("exec_count".into(), Value::from(1));
        session.notebook.cells[0]
            .meta
            .insert("exec_ms".into(), Value::from(17));
        let rev = session.revision;

        // Clean save to .tb
        session
            .request(
                Request::Save {
                    revision: rev,
                    path: Some(tb_path.clone()),
                    overwrite: true,
                    strip_outputs: true,
                },
                "cli",
            )
            .unwrap();

        // Live session outputs/exec_count/exec_ms must remain untouched!
        let live = session.snapshot();
        assert_eq!(live.cells[0].id, added.id);
        assert_eq!(live.cells[0].outputs.len(), 1);
        assert_eq!(live.cells[0].exec_count, Some(1));
        assert_eq!(live.cells[0].exec_ms, Some(17));

        // Written .tb file on disk must be stripped cleanly.
        let (on_disk_tb, _) = storage::read_notebook(&tb_path).unwrap();
        assert!(on_disk_tb.cells[0].outputs.is_empty());
        assert_eq!(on_disk_tb.cells[0].exec_count(), None);
        assert_eq!(on_disk_tb.cells[0].exec_ms(), None);

        // Clean Save As to .ipynb directly!
        session
            .request(
                Request::Save {
                    revision: session.revision,
                    path: Some(ipynb_path.clone()),
                    overwrite: true,
                    strip_outputs: true,
                },
                "cli",
            )
            .unwrap();
        let raw_ipynb: Value = serde_json::from_slice(&fs::read(&ipynb_path).unwrap()).unwrap();
        assert_eq!(raw_ipynb["nbformat"], 4);
        assert_eq!(raw_ipynb["cells"][0]["outputs"], serde_json::json!([]));
        assert!(raw_ipynb["cells"][0]["execution_count"].is_null());
        // Live session STILL has outputs intact!
        assert_eq!(session.snapshot().cells[0].outputs.len(), 1);

        // Non-clean save to .ipynb writes the live outputs to disk!
        session
            .request(
                Request::Save {
                    revision: session.revision,
                    path: None,
                    overwrite: false,
                    strip_outputs: false,
                },
                "cli",
            )
            .unwrap();
        let (reloaded_ipynb, _) = storage::read_notebook(&ipynb_path).unwrap();
        assert_eq!(reloaded_ipynb.cells[0].outputs.len(), 1);
        assert_eq!(reloaded_ipynb.cells[0].exec_count(), Some(1));
    }

    #[test]
    fn restart_and_run_all_wipes_kernel_and_executes_only_executable_cells() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);

        session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "val = 20".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap();
        session
            .request(
                Request::Add {
                    kind: CellKind::Markdown,
                    source: "# Note".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap();
        session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "(val + 22, 'stale_marker' in globals())".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap();

        let drive_until_idle = |session: &mut Session, rx: &Receiver<Message>| {
            session.advance();
            let deadline = Instant::now() + Duration::from_secs(10);
            while session.active.is_some() || !session.pending.is_empty() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let msg = rx.recv_timeout(remaining).expect("worker message");
                if let Message::Worker(generation, ev) = msg {
                    session.on_worker(generation, ev);
                    session.advance();
                }
            }
        };

        // Seed a stale live variable, then remove its cell from the notebook.
        let Reply::Run(seed) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "stale_marker = True".into(),
                    index: None,
                    run: Some("seed".into()),
                },
                "cli",
            )
            .unwrap()
        else {
            panic!("expected run");
        };
        drive_until_idle(&mut session, &rx);
        session
            .request(
                Request::Delete {
                    cell: seed.cell.unwrap(),
                    revision: seed.revision.unwrap(),
                },
                "cli",
            )
            .unwrap();
        let old_pid = session.kernel_pid;
        assert!(old_pid.is_some());
        assert!(session.python_version.is_some());

        // RestartAndRunAll should kill old worker and queue the 2 code cells (skipping markdown).
        let Reply::Runs(runs) = session.request(Request::RestartAndRunAll, "cli").unwrap() else {
            panic!("expected Runs");
        };
        assert_eq!(runs.len(), 2);
        drive_until_idle(&mut session, &rx);

        let snap = session.snapshot();
        assert_ne!(snap.kernel_pid, old_pid);
        assert!(snap.kernel_pid.is_some());
        assert!(snap.vars_generation > 0);
        assert_eq!(snap.cells[0].exec_count, Some(1));
        assert_eq!(snap.cells[1].exec_count, None);
        assert_eq!(snap.cells[2].exec_count, Some(2));
        assert_eq!(
            snap.cells[2].outputs[0].text.as_deref(),
            Some("(42, False)")
        );
    }

    #[test]
    fn extended_worker_rpcs_stdin_and_widgets_flow_through_session() {
        let mock_script = r#"
import json, os, socket, sys

def send(sock, obj):
    sock.sendall((json.dumps(obj) + "\n").encode("utf-8"))

with socket.socket(fileno=int(sys.argv[1])) as sock:
    send(sock, {"event": "ready", "version": 1, "pid": os.getpid(), "python_version": "3.13.1", "rss_bytes": 12345})
    with sock.makefile("rb") as ch:
        while line := ch.readline():
            msg = json.loads(line)
            cmd = msg["command"]
            if cmd == "inspect_vars":
                send(sock, {
                    "event": "variables",
                    "request_id": msg["request_id"],
                    "variables": [{"name": "alpha", "type_name": "int", "preview": "7"}],
                })
            elif cmd == "complete":
                send(sock, {
                    "event": "completions",
                    "request_id": msg["request_id"],
                    "items": [{"label": "alpha", "kind": "variable", "source": "runtime"}],
                })
            elif cmd == "execute":
                send(sock, {"event": "stdin_request", "run": msg["run"], "prompt": "Ask: ", "password": True})
            elif cmd == "stdin_reply":
                send(sock, {"event": "output", "run": msg["run"], "output": {"type": "stdout", "text": msg["text"]}})
                send(sock, {"event": "finished", "run": msg["run"], "outcome": "succeeded", "rss_bytes": 23456})
            elif cmd == "widget_update":
                pass
"#;
        let dir = tempfile::tempdir().unwrap();
        let python = client::resolve_python(None, dir.path()).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx.clone());
        let Reply::Cell(cell) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "alp".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };

        // Attach extended mock worker directly to session.
        session.worker_generation = 1;
        let (wtx, wrx) = mpsc::channel();
        let commands = tx.clone();
        thread::spawn(move || {
            for ev in wrx {
                if commands.send(Message::Worker(1, ev)).is_err() {
                    break;
                }
            }
        });
        let worker = Worker::start_with_script(&python, dir.path(), mock_script, wtx).unwrap();
        let info = worker.info().clone();
        session.kernel_pid = Some(info.pid);
        session.kernel_rss_bytes = info.rss_bytes;
        session.python_version = info.python_version;
        session.worker = Some(worker);

        assert_eq!(session.snapshot().python_version.as_deref(), Some("3.13.1"));
        assert_eq!(session.snapshot().kernel_rss_bytes, Some(12345));

        // 1. Deferred Variables RPC
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        let (_sig_tx, sig_rx) = mpsc::channel();
        session.handle_request_message(
            Envelope {
                version: 1,
                actor: "cli".into(),
                request: Request::Variables,
            },
            resp_tx,
            sig_rx,
        );
        let Message::Worker(generation, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected worker event");
        };
        session.on_worker(generation, ev);
        let Reply::Variables(vars) = resp_rx.recv_timeout(Duration::from_secs(2)).unwrap() else {
            panic!("expected Variables reply");
        };
        assert_eq!(vars.len(), 1);
        assert_eq!(vars[0].name, "alpha");

        // 2. Deferred Complete RPC
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        let (_sig_tx, sig_rx) = mpsc::channel();
        session.handle_request_message(
            Envelope {
                version: 1,
                actor: "cli".into(),
                request: Request::Complete {
                    cell: cell.id,
                    line: 0,
                    col: 3,
                    source: None,
                },
            },
            resp_tx,
            sig_rx,
        );
        let Message::Worker(generation, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected worker event");
        };
        session.on_worker(generation, ev);
        let Reply::Completions(items) = resp_rx.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("expected Completions reply");
        };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "alpha");

        // 3. StdinRequest -> Snapshot.stdin_prompt -> StdinReply -> Finished with updated RSS
        let Reply::Run(run) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "getpass()".into(),
                    index: None,
                    run: Some("ask-1".into()),
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        session.advance();
        let Message::Worker(generation, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!();
        };
        session.on_worker(generation, ev);
        let prompt = session
            .snapshot()
            .stdin_prompt
            .expect("stdin_prompt must be set");
        assert_eq!(prompt.run, run.id);
        assert_eq!(prompt.prompt, "Ask: ");
        assert!(prompt.password);

        session
            .request(
                Request::StdinReply {
                    run: run.id.clone(),
                    text: "secret".into(),
                },
                "cli",
            )
            .unwrap();
        assert!(session.snapshot().stdin_prompt.is_none());

        // Drain output + finished events
        for _ in 0..2 {
            let Message::Worker(generation, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap()
            else {
                panic!();
            };
            session.on_worker(generation, ev);
        }
        assert_eq!(session.runs[&run.id].outcome, Some(Outcome::Succeeded));
        assert_eq!(
            session.runs[&run.id].outputs[0].text.as_deref(),
            Some("secret")
        );
        assert_eq!(session.snapshot().kernel_rss_bytes, Some(23456));

        // 4. WidgetUpdate increments vars_generation
        let before_gen = session.snapshot().vars_generation;
        session
            .request(
                Request::WidgetUpdate {
                    widget_id: "w1".into(),
                    value: serde_json::json!(99),
                },
                "cli",
            )
            .unwrap();
        assert_eq!(session.snapshot().vars_generation, before_gen + 1);
    }

    #[test]
    fn connections_and_introspect_schema_use_cache_and_worker_rpc() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx.clone());
        let python = client::resolve_python(None, dir.path()).unwrap();

        let mock_script = r#"
import json, os, socket, sys

def send(sock, obj):
    sock.sendall((json.dumps(obj) + "\n").encode("utf-8"))

with socket.socket(fileno=int(sys.argv[1])) as sock:
    send(sock, {"event": "ready", "version": 1, "pid": os.getpid(), "python_version": "3.13.1", "rss_bytes": 12345})
    with sock.makefile("rb") as ch:
        while line := ch.readline():
            msg = json.loads(line)
            if msg["command"] == "introspect_schema":
                conn = msg.get("connection") or {}
                send(sock, {
                    "event": "schema",
                    "request_id": msg["request_id"],
                    "tables": [{
                        "name": f"tbl_{conn.get('name', 'none')}",
                        "columns": [{"name": "id", "dtype": "INTEGER"}],
                    }],
                })
"#;
        session.worker_generation = 1;
        let (wtx, wrx) = mpsc::channel();
        let commands = tx.clone();
        thread::spawn(move || {
            for ev in wrx {
                if commands.send(Message::Worker(1, ev)).is_err() {
                    break;
                }
            }
        });
        let worker = Worker::start_with_script(&python, dir.path(), mock_script, wtx).unwrap();
        session.worker = Some(worker);

        session.schema_cache_dir = Some(dir.path().join("schemas"));
        session.connections_path = Some(dir.path().join("connections.toml"));

        // Request::Connections includes implicit local DuckDB connection.
        let Reply::Connections(conns) = session.request(Request::Connections, "cli").unwrap()
        else {
            panic!("expected Connections reply");
        };
        assert!(conns.iter().any(|c| c.name == "local"));

        // Unknown connection returns a missing error without invoking the worker.
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        let (_sig_tx, sig_rx) = mpsc::channel();
        session.handle_request_message(
            Envelope {
                version: 1,
                actor: "cli".into(),
                request: Request::IntrospectSchema {
                    connection: "does_not_exist_conn_xyz".into(),
                    refresh: true,
                },
            },
            resp_tx,
            sig_rx,
        );
        let Reply::Error { code, .. } = resp_rx.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("expected error for unknown connection");
        };
        assert_eq!(code, "not_found");

        // Refreshing 'local' routes through the worker RPC, saves cache, and returns Reply::Schema.
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        let (_sig_tx, sig_rx) = mpsc::channel();
        session.handle_request_message(
            Envelope {
                version: 1,
                actor: "cli".into(),
                request: Request::IntrospectSchema {
                    connection: "local".into(),
                    refresh: true,
                },
            },
            resp_tx,
            sig_rx,
        );
        let Message::Worker(generation, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected schema worker event");
        };
        session.on_worker(generation, ev);
        let Reply::Schema(schema) = resp_rx.recv_timeout(Duration::from_secs(2)).unwrap() else {
            panic!("expected Schema reply");
        };
        assert_eq!(schema.connection, "local");
        assert_eq!(schema.tables.len(), 1);
        assert_eq!(schema.tables[0].name, "tbl_local");

        // Second request with refresh=false hits disk cache immediately without invoking worker.
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        let (_sig_tx, sig_rx) = mpsc::channel();
        session.handle_request_message(
            Envelope {
                version: 1,
                actor: "cli".into(),
                request: Request::IntrospectSchema {
                    connection: "local".into(),
                    refresh: false,
                },
            },
            resp_tx,
            sig_rx,
        );
        let Reply::Schema(cached) = resp_rx.recv_timeout(Duration::from_secs(2)).unwrap() else {
            panic!("expected cached Schema reply");
        };
        assert_eq!(cached, schema);
        assert!(rx.try_recv().is_err(), "cache hit should not call worker");
    }

    #[test]
    fn keep_undo_and_retry_keep_does_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());
        let run_id = "scratch-run-1".to_owned();
        session.runs.insert(
            run_id.clone(),
            Run {
                id: run_id.clone(),
                cell: None,
                revision: None,
                source: "40 + 2".into(),
                actor: "cli".into(),
                started: true,
                outcome: Some(Outcome::Succeeded),
                outputs: vec![Output {
                    kind: "execute_result".into(),
                    text: Some("42".into()),
                    ..Default::default()
                }],
                duration_ms: Some(1),
            },
        );
        session
            .run_actor_kinds
            .insert(run_id.clone(), ActorKind::Cli);

        let Reply::Cell(first) = session
            .apply(Request::Keep { id: run_id.clone() }, "cli", None)
            .unwrap()
        else {
            panic!("expected Cell reply from Keep");
        };
        assert_eq!(session.notebook.cells.len(), 1);

        let Reply::Snapshot(after_undo) =
            session.apply(Request::UndoStructure, "cli", None).unwrap()
        else {
            panic!("expected Snapshot after UndoStructure");
        };
        assert!(after_undo.cells.is_empty());

        // Calling Keep again after undoing the kept cell must not panic and must re-add it.
        let Reply::Cell(rekept) = session
            .apply(Request::Keep { id: run_id.clone() }, "cli", None)
            .unwrap()
        else {
            panic!("expected Cell reply on retry Keep");
        };
        assert_eq!(rekept.source, "40 + 2");
        assert_ne!(rekept.id, first.id);
        assert_eq!(session.notebook.cells.len(), 1);
    }

    #[test]
    fn verify_fails_fast_on_input_instead_of_hanging() {
        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("input-test.tb");
        let mut nb = Notebook {
            version: 1,
            metadata: Default::default(),
            cells: vec![StoredCell::new("input('name: ')".into())],
            extra: Default::default(),
        };
        storage::write_notebook(&nb_path, &mut nb).unwrap();
        let python = crate::client::resolve_python(None, dir.path()).unwrap();
        let report = verify(&nb_path, Some(&python)).unwrap();
        assert_eq!(report["passed"], serde_json::json!(false));
        let outputs = report["cells"][0]["outputs"].as_array().unwrap();
        assert_eq!(outputs[0]["ename"], "EOFError");
    }

    #[test]
    fn drive_pull_guard_rejects_unsafe_states_and_clears_undo_redo_on_reload() {
        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("synced.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        let hash = storage::write_notebook(&nb_path, &mut initial).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);
        session.file_hash = Some(hash);

        // Clean session passes pull guard.
        session.ensure_drive_pull_safe(&nb_path, false).unwrap();

        // Unsaved revision rejected when discard_local=false, allowed when discard_local=true.
        session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "unsaved = 2".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap();
        assert!(!session.undo_stack.is_empty());
        let err = session.ensure_drive_pull_safe(&nb_path, false).unwrap_err();
        assert!(err.message.contains("unsaved notebook edits"));
        session.ensure_drive_pull_safe(&nb_path, true).unwrap();

        // Save to clear dirty revision, then test active draft rejection / confirmed discard.
        session
            .request(
                Request::Save {
                    revision: session.revision,
                    path: None,
                    overwrite: false,
                    strip_outputs: false,
                },
                "cli",
            )
            .unwrap();
        session.drafts.insert(
            "editor-1".into(),
            Draft {
                cell: None,
                base_revision: None,
                base: String::new(),
                source: "typing".into(),
            },
        );
        let err = session.ensure_drive_pull_safe(&nb_path, false).unwrap_err();
        assert!(err.message.contains("drafts"));
        session.ensure_drive_pull_safe(&nb_path, true).unwrap();

        // Recovered drafts rejected when discard_local=false, allowed when discard_local=true.
        session.recovered_drafts.push(Draft {
            cell: None,
            base_revision: None,
            base: String::new(),
            source: "recovered".into(),
        });
        let err = session.ensure_drive_pull_safe(&nb_path, false).unwrap_err();
        assert!(err.message.contains("drafts"));
        session.ensure_drive_pull_safe(&nb_path, true).unwrap();

        // Active / pending runs ALWAYS block pull, even with discard_local=true.
        session.pending.push_back("pending-run".into());
        let err = session.ensure_drive_pull_safe(&nb_path, false).unwrap_err();
        assert!(err.message.contains("active or queued runs"));
        let err = session.ensure_drive_pull_safe(&nb_path, true).unwrap_err();
        assert!(err.message.contains("active or queued runs"));
        session.pending.clear();

        // External disk change ALWAYS blocks pull, even with discard_local=true.
        session.drafts.clear();
        session.recovered_drafts.clear();
        let mut external = Notebook {
            cells: vec![StoredCell::new("x = 'external'".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut external).unwrap();
        let err = session.ensure_drive_pull_safe(&nb_path, false).unwrap_err();
        assert_eq!(err.cause, Some(ErrorCause::FileChanged));
        let err = session.ensure_drive_pull_safe(&nb_path, true).unwrap_err();
        assert_eq!(err.cause, Some(ErrorCause::FileChanged));

        // Reload after pull updates notebook, clears undo/redo/kept/drafts, and keeps saved == revision.
        session.drafts.insert(
            "editor-1".into(),
            Draft {
                cell: None,
                base_revision: None,
                base: String::new(),
                source: "typing".into(),
            },
        );
        session.recovered_drafts.push(Draft {
            cell: None,
            base_revision: None,
            base: String::new(),
            source: "recovered".into(),
        });
        session.redo_stack.push_back(session.capture_structure());
        session.kept.insert("run-1".into(), "cell-1".into());
        let outcome = crate::drive::DriveSyncOutcome {
            action: "pulled".into(),
            conflict: false,
            local_path: nb_path.clone(),
            drive: crate::drive::DriveSyncMeta {
                file_id: "file-1".into(),
                name: "synced.ipynb".into(),
                web_view_link: None,
                last_synced_at: None,
                remote_modified_time: None,
                head_revision_id: None,
                state: crate::drive::DriveSyncState::Synced,
                message: None,
            },
            remote: None,
        };
        session
            .reload_after_drive_pull(&nb_path, outcome, "cli")
            .unwrap();
        assert_eq!(session.notebook.cells.len(), 1);
        assert_eq!(session.notebook.cells[0].source, "x = 'external'");
        assert_eq!(session.revision, session.saved);
        assert!(session.undo_stack.is_empty());
        assert!(session.redo_stack.is_empty());
        assert!(session.kept.is_empty());
        assert!(session.drafts.is_empty());
        assert!(session.recovered_drafts.is_empty());
    }

    #[test]
    fn recover_discard_clears_unknown_runs_while_restore_and_save_preserve_them() {
        let dir = tempfile::tempdir().unwrap();
        let nb_a = dir.path().join("discard_unknown.tb");
        let mut nb = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        let hash_a = storage::write_notebook(&nb_a, &mut nb).unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_a.clone()), tx);
        session.file_hash = Some(hash_a.clone());
        session.recovery_path = dir.path().join("rec_discard.json");
        session.unknown_runs = vec!["unknown-run-1".into()];
        session.recovery = Some(Recovery {
            path: Some(nb_a.clone()),
            base_hash: Some(hash_a.clone()),
            next_hash: None,
            notebook: session.notebook.clone(),
            edits: Vec::new(),
            revisions: session.revisions.clone(),
            drafts: Vec::new(),
            active: None,
            unknown_runs: vec!["unknown-run-1".into()],
        });
        storage::write_json(&session.recovery_path, session.recovery.as_ref().unwrap()).unwrap();

        // Explicit discard clears unknown_runs and removes the recovery file permanently.
        session
            .request(Request::Recover { restore: false }, "cli")
            .unwrap();
        assert!(session.unknown_runs.is_empty());
        assert!(!session.recovery_path.exists());
        // Subsequent save must not recreate the recovery file.
        session
            .request(
                Request::Save {
                    revision: session.revision,
                    path: None,
                    overwrite: false,
                    strip_outputs: false,
                },
                "cli",
            )
            .unwrap();
        assert!(!session.recovery_path.exists());

        // Restore preserves unacknowledged unknown_runs across subsequent saves.
        let nb_b = dir.path().join("restore_unknown.tb");
        let hash_b = storage::write_notebook(&nb_b, &mut nb).unwrap();
        let (tx2, _rx2) = mpsc::channel();
        let mut session2 = dummy_session_with(dir.path(), Some(nb_b.clone()), tx2);
        session2.file_hash = Some(hash_b.clone());
        session2.recovery_path = dir.path().join("rec_restore.json");
        session2.unknown_runs = vec!["unknown-run-2".into()];
        session2.recovery = Some(Recovery {
            path: Some(nb_b.clone()),
            base_hash: Some(hash_b.clone()),
            next_hash: None,
            notebook: session2.notebook.clone(),
            edits: Vec::new(),
            revisions: session2.revisions.clone(),
            drafts: Vec::new(),
            active: None,
            unknown_runs: vec!["unknown-run-2".into()],
        });
        storage::write_json(&session2.recovery_path, session2.recovery.as_ref().unwrap()).unwrap();

        session2
            .request(Request::Recover { restore: true }, "cli")
            .unwrap();
        assert_eq!(session2.unknown_runs, vec!["unknown-run-2".to_owned()]);
        session2
            .request(
                Request::Save {
                    revision: session2.revision,
                    path: None,
                    overwrite: false,
                    strip_outputs: false,
                },
                "cli",
            )
            .unwrap();
        assert_eq!(session2.unknown_runs, vec!["unknown-run-2".to_owned()]);
        assert!(
            session2.recovery_path.exists(),
            "unacknowledged unknown_runs must stay persisted across normal saves"
        );
    }

    #[test]
    fn worker_disconnect_cancels_queued_experiments_and_imports_without_degrading() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx.clone());
        let python = client::resolve_python(None, dir.path()).unwrap();
        let (wtx, _wrx) = mpsc::channel();
        session.worker_generation = 1;
        session.worker = Some(Worker::start(&python, dir.path(), wtx).unwrap());

        let exp_run = session.enqueue(None, None, "exp_var + 1".into(), "agent:1");
        session.guided.experiments.insert(
            exp_run.id.clone(),
            experiments::Queued {
                exploration: "explore-1".into(),
                notebook: None,
            },
        );
        let Reply::Run(import_run) = session
            .request(
                Request::EvalWithImports {
                    names: vec!["df".into()],
                    source: "len(df)".into(),
                    request_id: "imp-1".into(),
                },
                "cli",
            )
            .unwrap()
        else {
            panic!("expected Run");
        };
        let Reply::Run(plain_eval) = session
            .request(
                Request::Eval {
                    source: "1 + 1".into(),
                    request_id: "eval-1".into(),
                },
                "cli",
            )
            .unwrap()
        else {
            panic!("expected Run");
        };

        // Also test cancel cleans up guided.imports for another EvalWithImports run.
        let Reply::Run(cancel_import) = session
            .request(
                Request::EvalWithImports {
                    names: vec!["x".into()],
                    source: "x".into(),
                    request_id: "imp-cancel".into(),
                },
                "cli",
            )
            .unwrap()
        else {
            panic!("expected Run");
        };
        session.cancel(&cancel_import.id, "cli").unwrap();
        assert!(!session.guided.imports.contains_key(&cancel_import.id));

        session.on_worker(1, WorkerEvent::Disconnected("crash".into()));

        assert!(!session.pending.contains(&exp_run.id));
        assert!(!session.pending.contains(&import_run.id));
        assert!(session.pending.contains(&plain_eval.id));
        assert_eq!(session.runs[&exp_run.id].outcome, Some(Outcome::Canceled));
        assert!(session.runs[&exp_run.id].outputs.iter().any(|o| {
            o.text
                .as_deref()
                .unwrap_or("")
                .contains("exploration state")
        }));
        assert_eq!(
            session.runs[&import_run.id].outcome,
            Some(Outcome::Canceled)
        );
        assert!(session.runs[&import_run.id].outputs.iter().any(|o| {
            o.text
                .as_deref()
                .unwrap_or("")
                .contains("imported variable")
        }));
    }

    #[test]
    fn decided_reviews_do_not_exhaust_pending_cap_and_preserve_idempotency() {
        use crate::guided::{Action, Candidate, Mode, Policy, Submission};

        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("reviews.tb");
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);

        // Submit 150 auto-approved Live Turbo reviews across turns (>128 old cap).
        let mut last_id = String::new();
        for i in 0..150usize {
            let turn = format!("turn-{}", i / 5);
            let sub = Submission {
                turn: turn.clone(),
                request_id: format!("req-{i}"),
                policy: Policy {
                    mode: Mode::Live,
                    explore_turbo: false,
                    live_turbo: true,
                },
                anchor: None,
                action: Action::Cells {
                    cells: vec![Candidate {
                        cell: None,
                        revision: None,
                        kind: CellKind::Code,
                        source: format!("v = {i}"),
                    }],
                    run: false,
                },
            };
            let Reply::Review(review) = session
                .request(Request::SubmitReview { item: sub.clone() }, "agent:1")
                .unwrap()
            else {
                panic!("expected Review");
            };
            assert!(review.decision.is_some());
            last_id = review.id.clone();
            if i % 5 == 4 {
                session
                    .request(
                        Request::EndAgentTurn {
                            turn,
                            cancel: false,
                        },
                        "agent:1",
                    )
                    .unwrap();
            }
        }

        // Retry idempotency for a recent decided review still returns the same review ID.
        let retry_sub = Submission {
            turn: "turn-29".into(),
            request_id: "req-149".into(),
            policy: Policy {
                mode: Mode::Live,
                explore_turbo: false,
                live_turbo: true,
            },
            anchor: None,
            action: Action::Cells {
                cells: vec![Candidate {
                    cell: None,
                    revision: None,
                    kind: CellKind::Code,
                    source: "v = 149".into(),
                }],
                run: false,
            },
        };
        let Reply::Review(replayed) = session
            .request(Request::SubmitReview { item: retry_sub }, "agent:1")
            .unwrap()
        else {
            panic!("expected replayed Review");
        };
        assert_eq!(replayed.id, last_id);

        // Pending (undecided) reviews remain capped at 128 and survive EndAgentTurn for Cells.
        for i in 0..128usize {
            let sub = Submission {
                turn: "pending-turn".into(),
                request_id: format!("pending-{i}"),
                policy: Policy {
                    mode: Mode::Explore,
                    explore_turbo: false,
                    live_turbo: false,
                },
                anchor: None,
                action: Action::Cells {
                    cells: vec![Candidate {
                        cell: None,
                        revision: None,
                        kind: CellKind::Code,
                        source: format!("p = {i}"),
                    }],
                    run: false,
                },
            };
            let Reply::Review(review) = session
                .request(Request::SubmitReview { item: sub }, "agent:1")
                .unwrap()
            else {
                panic!("expected pending Review");
            };
            assert!(review.decision.is_none());
        }
        let overflow = Submission {
            turn: "pending-turn".into(),
            request_id: "pending-128".into(),
            policy: Policy {
                mode: Mode::Explore,
                explore_turbo: false,
                live_turbo: false,
            },
            anchor: None,
            action: Action::Cells {
                cells: vec![Candidate {
                    cell: None,
                    revision: None,
                    kind: CellKind::Code,
                    source: "overflow".into(),
                }],
                run: false,
            },
        };
        let err = session
            .request(Request::SubmitReview { item: overflow }, "agent:1")
            .unwrap_err();
        assert!(err.message.contains("Too many pending requests"));

        // Closing the turn keeps pending Cell proposals alive.
        session
            .request(
                Request::EndAgentTurn {
                    turn: "pending-turn".into(),
                    cancel: false,
                },
                "agent:1",
            )
            .unwrap();
        assert_eq!(session.guided.pending().len(), 128);
    }

    #[test]
    fn candidate_anchor_on_inherited_cell_clamps_insertion_while_edit_stays_rejected() {
        use crate::guided::{Action, Candidate, Decision, Mode, Policy, Submission};

        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("branch_anchor.tb");
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);

        let mut ids = Vec::new();
        for src in ["inherited_0 = 0", "inherited_1 = 1", "editable_2 = 2"] {
            let Reply::Cell(cell) = session
                .request(
                    Request::Add {
                        kind: CellKind::Code,
                        source: src.into(),
                        index: None,
                        run: None,
                    },
                    "cli",
                )
                .unwrap()
            else {
                panic!();
            };
            ids.push((cell.id, cell.revision));
        }
        // Mark first two cells as inherited read-only rows.
        session.branch.inherited = 2;

        // Proposing an edit to an inherited cell must still fail.
        let edit_inherited = Submission {
            turn: "t1".into(),
            request_id: "edit-inh".into(),
            policy: Policy {
                mode: Mode::Live,
                explore_turbo: false,
                live_turbo: false,
            },
            anchor: None,
            action: Action::Cells {
                cells: vec![Candidate {
                    cell: Some(ids[0].0.clone()),
                    revision: Some(ids[0].1),
                    kind: CellKind::Code,
                    source: "hacked = 1".into(),
                }],
                run: false,
            },
        };
        let err = session
            .request(
                Request::SubmitReview {
                    item: edit_inherited,
                },
                "agent:1",
            )
            .unwrap_err();
        assert!(err.message.contains("Inherited cells are read-only"));

        // Inserting with anchor on inherited cell 0 clamps insertion index to >= inherited (2).
        let insert_anchored = Submission {
            turn: "t1".into(),
            request_id: "ins-inh-anchor".into(),
            policy: Policy {
                mode: Mode::Live,
                explore_turbo: false,
                live_turbo: false,
            },
            anchor: Some(ids[0].clone()),
            action: Action::Cells {
                cells: vec![Candidate {
                    cell: None,
                    revision: None,
                    kind: CellKind::Code,
                    source: "inserted_after_inherited = 3".into(),
                }],
                run: false,
            },
        };
        let Reply::Review(pending) = session
            .request(
                Request::SubmitReview {
                    item: insert_anchored,
                },
                "agent:1",
            )
            .unwrap()
        else {
            panic!();
        };
        session
            .request(
                Request::ResolveReview {
                    id: pending.id,
                    decision: Decision::Add,
                },
                "cli",
            )
            .unwrap();
        assert_eq!(session.notebook.cells.len(), 4);
        assert_eq!(session.notebook.cells[0].source, "inherited_0 = 0");
        assert_eq!(session.notebook.cells[1].source, "inherited_1 = 1");
        assert_eq!(
            session.notebook.cells[2].source,
            "inserted_after_inherited = 3"
        );
        assert_eq!(session.notebook.cells[3].source, "editable_2 = 2");
    }

    #[test]
    fn async_checkpoint_capture_non_blocking_missing_dir_delete_and_colab_prune() {
        use crate::branches::{BranchRequest, CheckpointInfo};

        let mock_script = r#"
import json, os, socket, sys, time

def send(sock, obj):
    sock.sendall((json.dumps(obj) + "\n").encode("utf-8"))

with socket.socket(fileno=int(sys.argv[1])) as sock:
    send(sock, {"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024})
    with sock.makefile("rb") as ch:
        while line := ch.readline():
            msg = json.loads(line)
            cmd = msg["command"]
            if cmd == "execute":
                send(sock, {"event": "finished", "run": msg["run"], "outcome": "succeeded", "rss_bytes": 1024})
            elif cmd == "checkpoint_capture":
                time.sleep(0.15)
                cp_dir = os.path.join(msg["root"], msg["checkpoint_id"])
                os.makedirs(cp_dir, exist_ok=True)
                with open(os.path.join(cp_dir, "manifest.json"), "w") as fh:
                    fh.write("{}")
                send(sock, {
                    "event": "checkpoint",
                    "request_id": msg["request_id"],
                    "result": {
                        "checkpoint_id": msg["checkpoint_id"],
                        "manifest_sha256": "a" * 64,
                        "size_bytes": 1024,
                    },
                    "error": None,
                })
"#;
        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("cp_async.tb");
        let (tx, rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx.clone());
        let python = client::resolve_python(None, dir.path()).unwrap();

        session.worker_generation = 1;
        let (wtx, wrx) = mpsc::channel();
        let commands = tx.clone();
        thread::spawn(move || {
            for ev in wrx {
                if commands.send(Message::Worker(1, ev)).is_err() {
                    break;
                }
            }
        });
        let worker = Worker::start_with_script(&python, dir.path(), mock_script, wtx).unwrap();
        session.worker = Some(worker);

        // Execute a cell so capture_inputs has a last succeeded run.
        let Reply::Run(run) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "x = 10".into(),
                    index: None,
                    run: Some("run-cp-1".into()),
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        session.advance();
        let Message::Worker(gen_id, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!();
        };
        session.on_worker(gen_id, ev);
        assert_eq!(session.runs[&run.id].outcome, Some(Outcome::Succeeded));

        // 1. Dispatch async CreateCheckpoint -> Ping MUST succeed immediately while capture sleeps!
        let (cp_tx, cp_rx) = mpsc::sync_channel(1);
        let (_sig1, sig1_rx) = mpsc::channel();
        session.handle_request_message(
            Envelope {
                version: 1,
                actor: "cli".into(),
                request: Request::Branch {
                    action: BranchRequest::CreateCheckpoint {
                        names: vec!["x".into()],
                    },
                },
            },
            cp_tx,
            sig1_rx,
        );
        assert!(session.has_checkpoint_in_flight());

        let (ping_tx, ping_rx) = mpsc::sync_channel(1);
        let (_sig2, sig2_rx) = mpsc::channel();
        session.handle_request_message(
            Envelope {
                version: 1,
                actor: "cli".into(),
                request: Request::Ping,
            },
            ping_tx,
            sig2_rx,
        );
        assert_eq!(
            ping_rx.recv_timeout(Duration::from_millis(50)).unwrap(),
            Reply::Ok
        );

        let Message::Worker(gen_id, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!("expected WorkerEvent::Checkpoint");
        };
        session.on_worker(gen_id, ev);
        assert!(!session.has_checkpoint_in_flight());
        let Reply::Branch(state) = cp_rx.recv_timeout(Duration::from_secs(2)).unwrap() else {
            panic!("expected Branch reply");
        };
        assert_eq!(state.checkpoints.len(), 1);
        let cp_id = state.checkpoints[0].id.clone();

        // 2. Externally remove local checkpoint data directory, then DeleteCheckpoint succeeds!
        let branch_dir = dir.path().join("branches");
        let mut removed_data = false;
        for entry in fs::read_dir(&branch_dir).unwrap() {
            let proj = entry.unwrap().path();
            if proj.is_dir() {
                for fam in fs::read_dir(&proj).unwrap() {
                    let data_cp = fam.unwrap().path().join("data").join(&cp_id);
                    if data_cp.is_dir() {
                        fs::remove_dir_all(&data_cp).unwrap();
                        removed_data = true;
                    }
                }
            }
        }
        assert!(removed_data, "expected local checkpoint dir to exist");

        let Reply::Branch(after_del) = session
            .request(
                Request::Branch {
                    action: BranchRequest::DeleteCheckpoint { checkpoint: cp_id },
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        assert!(after_del.checkpoints.is_empty());
        assert_eq!(after_del.used_bytes, 0);
        assert!(
            after_del
                .notice
                .as_deref()
                .unwrap_or("")
                .contains("already missing")
        );

        // 3. Inject an expired Colab checkpoint record to verify pin protection, PruneCheckpoint,
        //    and finish_colab_delete_probe behavior.
        let mut family_json_path = None;
        for entry in fs::read_dir(&branch_dir).unwrap() {
            let proj = entry.unwrap().path();
            if proj.is_dir() {
                for fam in fs::read_dir(&proj).unwrap() {
                    let candidate = fam.unwrap().path().join("family.json");
                    if candidate.is_file() {
                        family_json_path = Some(candidate);
                    }
                }
            }
        }
        let family_path = family_json_path.expect("family.json exists");
        let mut raw_family: Value =
            serde_json::from_slice(&fs::read(&family_path).unwrap()).unwrap();
        let branch_id = raw_family["nodes"][0]["info"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let colab_cp_id = "0123456789abcdef0123456789abcdef";
        let frozen_path = family_path
            .parent()
            .unwrap()
            .join(format!("{colab_cp_id}.tb"));
        let mut frozen_nb = session.notebook.clone();
        let ctx_hash = storage::write_notebook(&frozen_path, &mut frozen_nb).unwrap();
        let colab_point = serde_json::json!({
            "info": CheckpointInfo {
                id: colab_cp_id.into(),
                branch: branch_id.clone(),
                cell: session.notebook.cells[0].id.clone(),
                run: run.id.clone(),
                created_ms: 1,
                names: vec!["x".into()],
                size_bytes: 2048,
                pinned: true,
                available: true,
                location: "Colab · T4".into(),
                downloaded: false,
                colab: true,
            },
            "manifest": "b".repeat(64),
            "context_hash": ctx_hash,
            "parent_hash": "c".repeat(64),
            "backend": {
                "kind": "colab",
                "runtime_name": "runtimes/expired-rt",
                "variant": "VARIANT_GPU",
                "accelerator": "NVIDIA_TESLA_T4",
                "shape": "SHAPE_STANDARD",
                "label": "Colab · T4"
            },
            "python": python,
        });
        raw_family["points"]
            .as_array_mut()
            .unwrap()
            .push(colab_point);
        storage::write_json(&family_path, &raw_family).unwrap();

        // Pinned Colab checkpoint cannot be pruned!
        let err = session
            .request(
                Request::Branch {
                    action: BranchRequest::PruneCheckpoint {
                        checkpoint: colab_cp_id.into(),
                    },
                },
                "cli",
            )
            .unwrap_err();
        assert!(err.message.contains("pinned"));

        // Unpin, then test probe rejection for transient error vs pruning on 404 expired runtime.
        session
            .request(
                Request::Branch {
                    action: BranchRequest::PinCheckpoint {
                        checkpoint: colab_cp_id.into(),
                        pinned: false,
                    },
                },
                "cli",
            )
            .unwrap();
        let transient = session.finish_colab_delete_probe(
            colab_cp_id,
            "runtimes/expired-rt",
            Err(anyhow::anyhow!("HTTP 503 Service Unavailable")),
        );
        assert!(matches!(transient, Reply::Error { .. }));

        // Explicit PruneCheckpoint removes local catalog entry & clears quota with distinct notice.
        let Reply::Branch(after_prune) = session
            .request(
                Request::Branch {
                    action: BranchRequest::PruneCheckpoint {
                        checkpoint: colab_cp_id.into(),
                    },
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        assert!(after_prune.checkpoints.is_empty());
        assert_eq!(after_prune.used_bytes, 0);
        assert!(
            after_prune
                .notice
                .as_deref()
                .unwrap_or("")
                .contains("without deleting remote Colab data")
        );
        assert!(!frozen_path.exists());
    }
}
