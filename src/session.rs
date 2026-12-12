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

mod stream;

const MAX_COMPLETED_RUNS: usize = 512;
const MAX_COMPLETED_RUN_BYTES: usize = 64 * 1024 * 1024;
const MAX_REQUEST_KEYS: usize = 2048;
const MAX_STRUCTURE_UNDO: usize = 50;
const WORKER_RPC_TIMEOUT: Duration = Duration::from_secs(3);
const SCHEMA_RPC_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
struct StructureSnapshot {
    cells: Vec<StoredCell>,
    revisions: HashMap<String, u64>,
    results: HashMap<String, u64>,
    kept: HashMap<String, String>,
}

#[derive(Clone)]
struct SqlRunSpec {
    connection: Option<String>,
    into: Option<String>,
}

enum WorkerRpcKind {
    Variables,
    Complete,
    IntrospectSchema { connection: String },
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
    respond: SyncSender<Reply>,
    deadline: Instant,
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
    runs: HashMap<String, Run>,
    run_actor_kinds: HashMap<String, ActorKind>,
    run_started_at: HashMap<String, Instant>,
    run_sql: HashMap<String, SqlRunSpec>,
    order: Vec<String>,
    pending: VecDeque<String>,
    pause: Option<Pause>,
    approved_source: Option<String>,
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
    session.analytics = crate::analytics::Session::start();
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
    let is_slow_request = matches!(
        &request.request,
        Request::SwitchBackend { .. }
            | Request::ColabUpload { .. }
            | Request::ColabDownload { .. }
            | Request::DriveSync { .. }
    ) || matches!(
        &request.request,
        Request::AtNotebook { request, .. }
            if matches!(
                request.as_ref(),
                Request::SwitchBackend { .. }
                    | Request::ColabUpload { .. }
                    | Request::ColabDownload { .. }
                    | Request::DriveSync { .. }
            )
    );
    let (respond, reply) = mpsc::sync_channel(1);
    let (signal, sent) = mpsc::channel();
    incoming
        .send(Message::Request(request, respond, sent))
        .map_err(|_| anyhow::anyhow!("session is closed"))?;
    let timeout = if is_slow_request {
        Duration::from_secs(90)
    } else {
        Duration::from_secs(20)
    };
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
            runs: HashMap::new(),
            run_actor_kinds: HashMap::new(),
            run_started_at: HashMap::new(),
            run_sql: HashMap::new(),
            order: vec![],
            pending: VecDeque::new(),
            pause: None,
            approved_source: None,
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
            backend: crate::colab::KernelBackend::Local,
            pending_colab_restart: false,
            drive,
            pending_worker_rpcs: HashMap::new(),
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
                    if self.config.lifetime == Lifetime::Editor
                        && !self.was_attached
                        && Instant::now() >= attach_deadline
                    {
                        self.stop = true;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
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
        if let Some(deferred) = self.try_defer_worker_rpc(&request.request) {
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
                            respond: response,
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
        #[cfg(test)]
        if let Some(dir) = self.schema_cache_dir.as_deref() {
            let path = crate::connections::SchemaCache::cache_path_in(dir, connection);
            return crate::connections::SchemaCache::load_from(&path);
        }
        crate::connections::SchemaCache::load(connection)
    }

    fn save_schema_cache(&self, cache: &crate::connections::SchemaCache) {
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
            Request::Variables | Request::Complete { .. } | Request::IntrospectSchema { .. } => {
                request
            }
            _ => return None,
        };
        match inner {
            Request::Variables => {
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
                let spec = match config.resolve_runtime_spec() {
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
                Self::send_empty_worker_rpc(pending);
            }
        }
    }

    fn fail_pending_worker_rpcs(&mut self) {
        for (_, pending) in self.pending_worker_rpcs.drain() {
            Self::send_empty_worker_rpc(pending);
        }
    }

    fn send_empty_worker_rpc(pending: PendingWorkerRpc) {
        let reply = match pending.kind {
            WorkerRpcKind::Variables => Reply::Variables(Vec::new()),
            WorkerRpcKind::Complete => Reply::Completions(Vec::new()),
            WorkerRpcKind::IntrospectSchema { connection } => Reply::Error {
                code: "unavailable".into(),
                message: format!(
                    "schema introspection for '{connection}' timed out or worker disconnected"
                ),
                cause: Some(ErrorCause::Disconnected),
            },
        };
        let _ = pending.respond.send(reply);
    }

    fn shutdown(&mut self) {
        self.fail_pending_worker_rpcs();
        self.replay.close();
        drop(self.worker.take());
        self.kernel_pid = None;
        self.kernel_rss_bytes = None;
        self.stdin_prompt = None;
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
                self.push_structure_undo(before);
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
                self.push_structure_undo(before);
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
            Request::DriveSync { force, pull } => self.drive_sync(force, pull, actor)?,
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
            Request::UndoStructure => self.undo_structure(actor)?,
            Request::RedoStructure => self.redo_structure(actor)?,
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
                self.push_structure_undo(before);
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
        self.approved_source = None;
        self.execution_count = 0;
        self.results.clear();
        self.prune_runs(None);
        self.emit("kernel_restarted", None, Some(actor), None);
        self.replay.invalidate();
        Ok(Reply::Ok)
    }

    fn switch_backend(&mut self, target: crate::colab::KernelTarget, actor: &str) -> Response {
        let py_hint =
            (!self.config.python.as_os_str().is_empty()).then_some(self.config.python.as_path());
        let previous_backend = self.backend.clone();
        let next_backend = match target {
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
                let rt = crate::colab::create_runtime(py_hint, &spec)?;
                rt.to_backend()
            }
        };

        self.worker_generation += 1;
        drop(self.worker.take());
        self.fail_pending_worker_rpcs();
        self.kernel_pid = None;
        self.kernel_rss_bytes = None;
        self.stdin_prompt = None;
        self.pending_colab_restart = false;
        self.backend = next_backend;

        if self.backend.is_colab()
            && let Err(err) = self.ensure_worker()
        {
            self.backend = previous_backend;
            return Err(err.into());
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
        self.approved_source = None;
        self.execution_count = 0;
        self.results.clear();
        self.prune_runs(None);
        self.emit("backend_switched", None, Some(actor), None);
        self.replay.invalidate();
        Ok(Reply::Snapshot(self.snapshot()))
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

    fn drive_sync(&mut self, force: bool, pull: bool, actor: &str) -> Response {
        let path =
            self.config.path.clone().ok_or_else(|| {
                Fault::conflict("save the notebook before syncing with Google Drive")
            })?;
        if !pull && self.revision != self.saved {
            self.save(self.revision, None, false, false, actor)?;
        }
        let py_hint =
            (!self.config.python.as_os_str().is_empty()).then_some(self.config.python.as_path());
        let outcome = crate::drive::sync_notebook(py_hint, &path, force, pull)?;
        if pull && !outcome.conflict {
            let (notebook, hash) = storage::read_notebook(&path)?;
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
            self.loaded_output_generation = self.sequence + 1;
            self.cell_output_generations.clear();
            let _ = self.checkpoint();
        }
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
        StructureSnapshot {
            cells: self.notebook.cells.clone(),
            revisions: self.revisions.clone(),
            results: self.results.clone(),
            kept: self.kept.clone(),
        }
    }

    fn push_structure_undo(&mut self, snapshot: StructureSnapshot) {
        self.undo_stack.push_back(snapshot);
        while self.undo_stack.len() > MAX_STRUCTURE_UNDO {
            self.undo_stack.pop_front();
        }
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
        self.push_structure_undo(before);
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
        self.push_structure_undo(before);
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
        self.push_structure_undo(before);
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
        self.push_structure_undo(before);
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
        self.push_structure_undo(before);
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
            "cell_sql_meta_changed",
            None,
            Some(self.actor(actor)),
            None,
            Some(change),
            None,
        );
        Ok(Reply::Cell(self.cell_view(&self.notebook.cells[index])))
    }

    fn undo_structure(&mut self, actor: &str) -> Response {
        let Some(previous) = self.undo_stack.pop_back() else {
            return Err(Fault::conflict("nothing to undo"));
        };
        let current = self.capture_structure();
        self.notebook.cells = previous.cells;
        self.revisions = previous.revisions;
        self.results = previous.results;
        self.kept = previous.kept;
        self.revision += 1;
        if let Err(error) = self.checkpoint() {
            let reverted = self.capture_structure();
            self.notebook.cells = current.cells;
            self.revisions = current.revisions;
            self.results = current.results;
            self.kept = current.kept;
            self.revision -= 1;
            self.undo_stack.push_back(reverted);
            return Err(error.into());
        }
        self.redo_stack.push_back(current);
        while self.redo_stack.len() > MAX_STRUCTURE_UNDO {
            self.redo_stack.pop_front();
        }
        self.loaded_output_generation = self.sequence + 1;
        self.cell_output_generations.clear();
        self.emit("structure_undone", None, Some(actor), None);
        self.replay.invalidate();
        Ok(Reply::Snapshot(self.snapshot()))
    }

    fn redo_structure(&mut self, actor: &str) -> Response {
        let Some(next) = self.redo_stack.pop_back() else {
            return Err(Fault::conflict("nothing to redo"));
        };
        let current = self.capture_structure();
        self.notebook.cells = next.cells;
        self.revisions = next.revisions;
        self.results = next.results;
        self.kept = next.kept;
        self.revision += 1;
        if let Err(error) = self.checkpoint() {
            let reverted = self.capture_structure();
            self.notebook.cells = current.cells;
            self.revisions = current.revisions;
            self.results = current.results;
            self.kept = current.kept;
            self.revision -= 1;
            self.redo_stack.push_back(reverted);
            return Err(error.into());
        }
        self.undo_stack.push_back(current);
        while self.undo_stack.len() > MAX_STRUCTURE_UNDO {
            self.undo_stack.pop_front();
        }
        self.loaded_output_generation = self.sequence + 1;
        self.cell_output_generations.clear();
        self.emit("structure_redone", None, Some(actor), None);
        self.replay.invalidate();
        Ok(Reply::Snapshot(self.snapshot()))
    }

    fn restart_and_run_all(&mut self, actor: &str) -> Response {
        self.restart_kernel(None, actor)?;
        let targets: Vec<_> = self
            .notebook
            .cells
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
        if let Some(cell_id) = &cell
            && let Some(stored) = self.notebook.cells.iter().find(|c| &c.id == cell_id)
            && stored.kind == CellKind::Sql
        {
            self.run_sql.insert(
                id.clone(),
                SqlRunSpec {
                    connection: stored.sql_connection(),
                    into: stored.sql_into(),
                },
            );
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
                if !cell.kind.is_executable() {
                    return Err(Fault::invalid("markdown cells cannot be executed"));
                }
                if cell.kind == CellKind::Sql {
                    self.run_sql.insert(
                        pause.run.clone(),
                        SqlRunSpec {
                            connection: cell.sql_connection(),
                            into: cell.sql_into(),
                        },
                    );
                } else {
                    self.run_sql.remove(&pause.run);
                }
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
                self.run_started_at.insert(id.clone(), Instant::now());
                self.emit("run_started", Some(&id), None, None);
            }
            Err(error) => {
                self.add_output(&id, error_output(&format!("{error:#}")));
                self.finish(&id, Outcome::Failed, PauseReason::RunFailed);
            }
        }
    }

    fn ensure_worker(&mut self) -> Result<()> {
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
        if self.worker.is_none() {
            self.worker_generation += 1;
            let generation = self.worker_generation;
            let (tx, rx) = mpsc::channel();
            let commands = self.commands.clone();
            thread::spawn(move || {
                for event in rx {
                    if commands.send(Message::Worker(generation, event)).is_err() {
                        break;
                    }
                }
            });
            let worker = match &self.backend {
                crate::colab::KernelBackend::Local => {
                    Worker::start(&self.config.python, &self.config.cwd, tx)?
                }
                crate::colab::KernelBackend::Colab {
                    runtime_name,
                    kernel_id,
                    ..
                } => {
                    let connect = serde_json::json!({
                        "command": "connect",
                        "runtime_name": runtime_name,
                        "kernel_id": kernel_id,
                        "restart": self.pending_colab_restart,
                    });
                    let w =
                        Worker::start_colab(&self.config.python, &self.config.cwd, &connect, tx)?;
                    self.pending_colab_restart = false;
                    w
                }
            };
            let info = worker.info().clone();
            self.kernel_pid = Some(info.pid);
            self.kernel_rss_bytes = info.rss_bytes;
            if let Some(version) = info.python_version {
                self.python_version = Some(version);
            }
            if let (crate::colab::KernelBackend::Colab { kernel_id, .. }, Some(remote_kernel_id)) =
                (&mut self.backend, info.kernel_id)
            {
                *kernel_id = Some(remote_kernel_id);
            }
            self.worker = Some(worker);
        }
        Ok(())
    }

    fn start_run(&mut self, id: &str) -> Result<()> {
        self.ensure_worker()?;
        let source = self.runs[id].source.clone();
        if let Some(sql) = self.run_sql.get(id).cloned() {
            ensure!(
                self.worker.as_ref().expect("worker exists").info().extended,
                "SQL cell execution requires an updated Python worker runtime"
            );
            let config = self.resolve_sql_connection(sql.connection.as_deref())?;
            let spec = config.resolve_runtime_spec()?;
            self.worker.as_mut().expect("worker exists").execute_sql(
                id,
                &source,
                Some(&spec),
                sql.into.as_deref(),
            )
        } else {
            self.worker
                .as_mut()
                .expect("worker exists")
                .execute(id, &source)
        }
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
                self.vars_generation += 1;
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
            WorkerEvent::Variables {
                request_id,
                variables,
            } => {
                if let Some(pending) = self.pending_worker_rpcs.remove(&request_id) {
                    let _ = pending.respond.send(Reply::Variables(variables));
                }
            }
            WorkerEvent::Completions { request_id, items } => {
                if let Some(pending) = self.pending_worker_rpcs.remove(&request_id) {
                    let _ = pending.respond.send(Reply::Completions(items));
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
                    let _ = pending.respond.send(reply);
                }
            }
            WorkerEvent::Disconnected(message) => {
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
        let run = self.runs.get_mut(id).expect("active run");
        run.outcome = Some(outcome);
        run.duration_ms = duration_ms;
        if outcome == Outcome::Succeeded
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
            .find(|(_, cell)| Some(&cell.id) == run.cell.as_ref() && cell.kind.is_executable());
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
        let mut updated = self.notebook.clone();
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
        record.notebook = if strip_outputs {
            self.notebook.clone()
        } else {
            updated.clone()
        };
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
        if strip_outputs {
            for key in ["created", "modified"] {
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
        self.edits.prune();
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

        // Seed a stale variable in the initial worker.
        session
            .request(
                Request::Eval {
                    source: "stale_marker = True".into(),
                    request_id: "seed".into(),
                },
                "cli",
            )
            .unwrap();
        drive_until_idle(&mut session, &rx);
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
                Request::Eval {
                    source: "getpass()".into(),
                    request_id: "ask-1".into(),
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
}
