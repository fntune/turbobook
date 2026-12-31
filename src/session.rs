use crate::{
    client::{self, Config},
    history::{self, History, JournalEdit, RequestKey},
    journal::{self, CellResult, Entry, Journal},
    protocol::*,
    storage::{self, Notebook, Recovery, StoredCell},
    worker::{NotebookRuntime, Worker, WorkerEvent},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs,
    io::{BufReader, ErrorKind, Read},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

mod blocks;
mod branches;
use blocks::{StructureAction, UndoGuard};
mod executions;
mod experiments;
mod reviews;
mod stream;
use reviews::{AgentState, ReviewOutcomeStore};

const MAX_COMPLETED_RUNS: usize = 512;
const MAX_COMPLETED_RUN_BYTES: usize = 64 * 1024 * 1024;
const MAX_REQUEST_KEYS: usize = 2048;
const MAX_STRUCTURE_UNDO: usize = 50;
// Loading the child and saving a marked run both wait for checkpoint I/O.
const CHECKPOINT_TIMEOUT: Duration = Duration::from_secs(360);
const CHECKPOINT_REPLY_MARGIN: Duration = Duration::from_secs(5);
const CHECKPOINT_OP_TIMEOUT: Duration = CHECKPOINT_TIMEOUT.saturating_sub(CHECKPOINT_REPLY_MARGIN);
// Covers Python's 6s variable inspection timeout with margin.
const WORKER_RPC_TIMEOUT: Duration = Duration::from_secs(8);
const SCHEMA_RPC_TIMEOUT: Duration = Duration::from_secs(10);
// Unified end-to-end backend switch deadlines across allocation/lookup + worker startup.
const BACKEND_SWITCH_COLAB_NEW_TIMEOUT: Duration = Duration::from_secs(185);
const BACKEND_SWITCH_COLAB_EXISTING_TIMEOUT: Duration = Duration::from_secs(110);
const BACKEND_SWITCH_SANDBOX_TIMEOUT: Duration = Duration::from_secs(25);
const COLAB_CLEANUP_REPLY_MARGIN: Duration = Duration::from_secs(5);
const COLAB_SYNC_CLEANUP_MIN_BUDGET: Duration =
    crate::colab::COLAB_FAST_API_TIMEOUT.saturating_add(COLAB_CLEANUP_REPLY_MARGIN);
const MAX_EXPIRED_CHECKPOINTS: usize = 256;
const MAX_COMPLETED_REMOTE_CAPTURE_CLEANUPS: usize = 512;
const SHUTDOWN_FORWARDER_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

fn should_defer_colab_cleanup(deadline: Instant, now: Instant) -> bool {
    deadline.saturating_duration_since(now) < COLAB_SYNC_CLEANUP_MIN_BUDGET
}

#[derive(Clone)]
struct StructureSnapshot {
    content_bytes: usize,
    worker_generation: u64,
    kernel_generation: u64,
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::session) struct UnresolvedRemoteCaptureCleanup {
    pub(in crate::session) checkpoint_id: String,
    pub(in crate::session) runtime_name: String,
    pub(in crate::session) manifest_sha256: String,
}

#[derive(Clone, Debug)]
struct InFlightRemoteCaptureCleanup {
    worker_generation: u64,
    checkpoint_id: String,
    runtime_name: String,
    manifest_sha256: String,
    deadline: Instant,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RetiringWorkerState {
    process_exited: bool,
    forwarder_closed: bool,
}

enum ExpiredCheckpointOp {
    Capture {
        checkpoint_id: String,
        backend: crate::colab::KernelBackend,
        runtime_name: Option<String>,
        worker_generation: u64,
        late_manifest_sha256: Option<String>,
    },
    Download {
        checkpoint_id: String,
        worker_generation: u64,
        deadline: Instant,
    },
    Delete {
        checkpoint_id: String,
        worker_generation: u64,
        deadline: Instant,
    },
}

impl ExpiredCheckpointOp {
    fn worker_generation(&self) -> u64 {
        match self {
            Self::Capture {
                worker_generation, ..
            }
            | Self::Download {
                worker_generation, ..
            }
            | Self::Delete {
                worker_generation, ..
            } => *worker_generation,
        }
    }
}

struct PreparedBackendSwitch {
    backend: crate::colab::KernelBackend,
    // Field order matters: `worker` drops before `allocation` so the remote kernel disconnects
    // before any abandoned newly-allocated Colab runtime is deleted.
    worker: Worker,
    rx: Receiver<WorkerEvent>,
    allocation: Option<crate::colab::OwnedColabAllocation>,
    discovered_python: Option<(String, PathBuf)>,
}

enum AsyncResult {
    DrivePull {
        actor: String,
        path: PathBuf,
        discard_local: bool,
        expected_revision: u64,
        expected_file_hash: Option<String>,
        expected_draft_generation: u64,
        result: Result<crate::drive::StagedDrivePull>,
        respond: SyncSender<Reply>,
    },
    DrivePush {
        actor: String,
        path: PathBuf,
        result: Result<crate::drive::DriveSyncOutcome>,
        respond: SyncSender<Reply>,
    },
    BackendSwitched {
        actor: String,
        deadline: Instant,
        result: Result<PreparedBackendSwitch>,
        deferred_cleanup: Option<(Option<Worker>, Option<crate::colab::OwnedColabAllocation>)>,
        respond: SyncSender<Reply>,
    },
    ColabReleaseFinished {
        actor: String,
        runtime_name: Option<String>,
        result: Result<Option<String>>,
    },
    ColabCheckpointDeleteProbe {
        checkpoint_id: String,
        runtime_name: String,
        deadline: Instant,
        result: crate::colab::RuntimeProbe,
        respond: SyncSender<Reply>,
    },
    CheckpointWorkerReconnected {
        action: branches::PendingReconnectCheckpoint,
        expected_generation: u64,
        expected_backend: crate::colab::KernelBackend,
        deadline: Instant,
        outcome: branches::ReconnectWorkerOutcome,
        colab_probe: Option<crate::colab::RuntimeProbe>,
        respond: SyncSender<Reply>,
    },
    OldWorkerExited {
        generation: u64,
    },
    WorkerForwarderClosed {
        generation: u64,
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
    MarkedCapture {
        run_id: String,
        actor: Actor,
        cell: String,
    },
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

struct BoundedSet<T> {
    order: VecDeque<T>,
    values: HashSet<T>,
    limit: usize,
}

impl<T: Clone + Eq + std::hash::Hash> BoundedSet<T> {
    fn new(limit: usize) -> Self {
        Self {
            order: VecDeque::new(),
            values: HashSet::new(),
            limit,
        }
    }

    fn contains(&self, value: &T) -> bool {
        self.values.contains(value)
    }

    fn insert(&mut self, value: T) {
        if self.values.insert(value.clone()) {
            self.order.push_back(value);
        }
        while self.values.len() > self.limit {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.values.remove(&oldest);
        }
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
        if let Some(refusal) = error.downcast_ref::<SessionRefusal>() {
            let code = match refusal.code.as_str() {
                "conflict" => "conflict",
                "changed" => "changed",
                "invalid" => "invalid",
                "not_found" => "not_found",
                "unavailable" => "unavailable",
                _ => "session_error",
            };
            return Self {
                cause: refusal.cause.or_else(|| ErrorCause::from_error(&error)),
                code,
                message: refusal.message.clone(),
            };
        }
        Self {
            cause: ErrorCause::from_error(&error),
            code: "session_error",
            message: format!("{error:#}"),
        }
    }
}

enum Message {
    Request(Envelope, SyncSender<Reply>, Receiver<()>, Option<Instant>),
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
    highest_cell_revisions: HashMap<String, u64>,
    results: HashMap<String, u64>,
    cell_output_generations: HashMap<String, u64>,
    loaded_output_generation: u64,
    revision: u64,
    saved: u64,
    execution_count: usize,
    file_hash: Option<String>,
    worker: Option<Worker>,
    worker_generation: u64,
    kernel_generation: u64,
    commands: Sender<Message>,
    active: Option<String>,
    active_execution: Option<executions::Receipt>,
    active_experiment: Option<experiments::NotebookIdentity>,
    runs: HashMap<String, Run>,
    run_actor_kinds: HashMap<String, ActorKind>,
    run_started_at: HashMap<String, Instant>,
    run_kernel_generations: HashMap<String, u64>,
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
    draft_generation: u64,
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
    stdin_prompt_sequence: u64,
    kernel_pid: Option<u32>,
    kernel_rss_bytes: Option<u64>,
    python_version: Option<String>,
    vars_generation: u64,
    backend: crate::colab::KernelBackend,
    pending_colab_restart: bool,
    drive: Option<crate::drive::DriveSyncMeta>,
    pending_worker_rpcs: HashMap<String, PendingWorkerRpc>,
    expired_checkpoints: HashMap<String, ExpiredCheckpointOp>,
    unresolved_remote_capture_cleanups: HashMap<String, UnresolvedRemoteCaptureCleanup>,
    dirty_remote_capture_cleanups: HashSet<String>,
    loaded_remote_capture_cleanups: HashSet<String>,
    in_flight_remote_capture_cleanups: HashMap<String, InFlightRemoteCaptureCleanup>,
    expired_remote_capture_cleanups: HashMap<String, InFlightRemoteCaptureCleanup>,
    completed_remote_capture_cleanups: BoundedSet<(String, String, String)>,
    widget_update_sequences: HashMap<(String, String), u64>,
    reopen_required: Option<String>,
    retiring_workers: HashMap<u64, RetiringWorkerState>,
    active_worker_forwarders: HashSet<u64>,
    worker_forwarder_handles: HashMap<u64, JoinHandle<()>>,
    checkpoint_probe_in_flight: bool,
    checkpoint_reconnect_in_flight: bool,
    checkpoint_reconnect_cancel: Option<Arc<AtomicBool>>,
    checkpoint_reconnect_task: Option<JoinHandle<()>>,
    switch_backend_in_flight: bool,
    switch_backend_cancel: Option<Arc<AtomicBool>>,
    switch_backend_task: Option<JoinHandle<()>>,
    switch_backend_deadline: Option<Instant>,
    pending_release_runtimes: HashSet<String>,
    background_release_tasks: Vec<JoinHandle<()>>,
    last_colab_cleanup: Option<String>,
    drive_sync_in_flight: bool,
    drive_sync_operation_id: Option<String>,
    last_drive_pull_outcome: Option<DrivePullCompletion>,
    guided: AgentState,
    review_outcomes: ReviewOutcomeStore,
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
            if let Ok(Message::Request(_, response, sent, _)) =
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

#[derive(Clone, Copy, Default)]
struct ConnectionTimeoutOverrides {
    colab_switch: Option<Duration>,
    checkpoint: Option<Duration>,
    inspect: Option<Duration>,
    schema: Option<Duration>,
}

fn handle_connection(stream: UnixStream, incoming: &Sender<Message>) -> Result<()> {
    handle_connection_with_timeouts(stream, incoming, ConnectionTimeoutOverrides::default())
}

fn handle_connection_with_timeouts(
    stream: UnixStream,
    incoming: &Sender<Message>,
    overrides: ConnectionTimeoutOverrides,
) -> Result<()> {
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
    let inner_req = match &request.request {
        Request::AtNotebook { request, .. } => request.as_ref(),
        request => request,
    };
    let (timeout, operation_deadline) = match inner_req {
        Request::SwitchBackend {
            target: crate::colab::KernelTarget::ColabNew { .. },
        } => {
            let op_timeout = overrides
                .colab_switch
                .unwrap_or(BACKEND_SWITCH_COLAB_NEW_TIMEOUT);
            let recv_margin = overrides
                .colab_switch
                .map(|_| Duration::from_secs(2))
                .unwrap_or(Duration::from_secs(5));
            (op_timeout + recv_margin, Some(Instant::now() + op_timeout))
        }
        Request::SwitchBackend {
            target: crate::colab::KernelTarget::ColabExisting { .. },
        } => {
            let op_timeout = overrides
                .colab_switch
                .unwrap_or(BACKEND_SWITCH_COLAB_EXISTING_TIMEOUT);
            let recv_margin = overrides
                .colab_switch
                .map(|_| Duration::from_secs(2))
                .unwrap_or(Duration::from_secs(5));
            (op_timeout + recv_margin, Some(Instant::now() + op_timeout))
        }
        Request::SwitchBackend {
            target: crate::colab::KernelTarget::Sandbox,
        } => (
            Duration::from_secs(45),
            Some(Instant::now() + BACKEND_SWITCH_SANDBOX_TIMEOUT),
        ),
        Request::SwitchBackend { .. } => (Duration::from_secs(45), None),
        Request::ColabUpload { .. } | Request::ColabDownload { .. } => (
            Duration::from_secs(165),
            Some(Instant::now() + Duration::from_secs(155)),
        ),
        Request::DriveSync { .. } => (Duration::from_secs(130), None),
        Request::Branch { .. } | Request::ResolveReview { .. } => match overrides.checkpoint {
            Some(op_timeout) => (
                op_timeout + Duration::from_secs(2),
                Some(Instant::now() + op_timeout),
            ),
            None => (
                CHECKPOINT_TIMEOUT,
                Some(Instant::now() + CHECKPOINT_OP_TIMEOUT),
            ),
        },
        Request::Ping => (CHECKPOINT_TIMEOUT, None),
        Request::Variables => {
            let op_timeout = overrides.inspect.unwrap_or(WORKER_RPC_TIMEOUT);
            let recv_timeout = overrides
                .inspect
                .map(|d| d + Duration::from_secs(2))
                .unwrap_or(Duration::from_secs(20));
            (recv_timeout, Some(Instant::now() + op_timeout))
        }
        Request::Complete { .. } => {
            let op_timeout = overrides.inspect.unwrap_or(WORKER_RPC_TIMEOUT);
            let recv_timeout = overrides
                .inspect
                .map(|d| d + Duration::from_secs(2))
                .unwrap_or(Duration::from_secs(20));
            (recv_timeout, Some(Instant::now() + op_timeout))
        }
        Request::IntrospectSchema { .. } => {
            let op_timeout = overrides.schema.unwrap_or(SCHEMA_RPC_TIMEOUT);
            let recv_timeout = overrides
                .schema
                .map(|d| d + Duration::from_secs(2))
                .unwrap_or(Duration::from_secs(20));
            (recv_timeout, Some(Instant::now() + op_timeout))
        }
        Request::Explore { .. } => (reviews::EXPLORE_REQUEST_TIMEOUT, None),
        // Colab may still be returning the kernel ID needed for worker shutdown.
        Request::Stop { .. }
        | Request::StopForBranchDeletion { .. }
        | Request::RestartKernel { .. }
        | Request::RestartAndRunAll => (Duration::from_secs(50), None),
        _ => (Duration::from_secs(20), None),
    };
    let (respond, reply) = mpsc::sync_channel(1);
    let (signal, sent) = mpsc::channel();
    incoming
        .send(Message::Request(request, respond, sent, operation_deadline))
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
    if let Some(path) = path {
        return storage::recovery_path_for_notebook(path);
    }
    Ok(storage::recovery_dir()?.join(format!("{}.json", config.id)))
}

fn session_records_recent_paths() -> bool {
    !cfg!(all(target_os = "macos", feature = "mac-app-store"))
}

impl Session {
    fn load(config: Config, commands: Sender<Message>) -> Result<Self> {
        let (notebook, file_hash) = read_at(config.path.as_deref())?;
        let revisions: HashMap<String, u64> = notebook
            .cells
            .iter()
            .map(|cell| (cell.id.clone(), cell.source_revision()))
            .collect();
        let highest_cell_revisions: HashMap<String, u64> = notebook
            .cells
            .iter()
            .map(|cell| {
                (
                    cell.id.clone(),
                    cell.source_revision()
                        .max(cell.result_revision().unwrap_or(0)),
                )
            })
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
        let unresolved_remote_capture_cleanups: HashMap<String, UnresolvedRemoteCaptureCleanup> =
            branch
                .load_remote_capture_cleanups()
                .unwrap_or_default()
                .into_iter()
                .map(|entry| (entry.checkpoint_id.clone(), entry))
                .collect();
        let loaded_remote_capture_cleanups: HashSet<String> =
            unresolved_remote_capture_cleanups.keys().cloned().collect();
        let mut unknown_runs = recovery
            .as_ref()
            .map(|entry| entry.unknown_runs.clone())
            .unwrap_or_default();
        if let Some(run) = recovery.as_ref().and_then(|entry| entry.active.clone())
            && !unknown_runs.contains(&run)
        {
            unknown_runs.push(run);
        }
        if session_records_recent_paths()
            && !branch.child()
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
            highest_cell_revisions,
            results: HashMap::new(),
            cell_output_generations: HashMap::new(),
            loaded_output_generation: 0,
            revision: 1,
            saved: 1,
            execution_count: 0,
            file_hash,
            worker: None,
            worker_generation: 0,
            kernel_generation: 0,
            commands,
            active: None,
            active_execution: None,
            active_experiment: None,
            runs: HashMap::new(),
            run_actor_kinds: HashMap::new(),
            run_started_at: HashMap::new(),
            run_kernel_generations: HashMap::new(),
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
            draft_generation: 0,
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
            stdin_prompt_sequence: 0,
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            backend: branch.backend.clone(),
            branch,
            pending_colab_restart: false,
            drive,
            pending_worker_rpcs: HashMap::new(),
            expired_checkpoints: HashMap::new(),
            unresolved_remote_capture_cleanups,
            dirty_remote_capture_cleanups: HashSet::new(),
            loaded_remote_capture_cleanups,
            in_flight_remote_capture_cleanups: HashMap::new(),
            expired_remote_capture_cleanups: HashMap::new(),
            completed_remote_capture_cleanups: BoundedSet::new(
                MAX_COMPLETED_REMOTE_CAPTURE_CLEANUPS,
            ),
            widget_update_sequences: HashMap::new(),
            reopen_required: None,
            retiring_workers: HashMap::new(),
            active_worker_forwarders: HashSet::new(),
            worker_forwarder_handles: HashMap::new(),
            checkpoint_probe_in_flight: false,
            checkpoint_reconnect_in_flight: false,
            checkpoint_reconnect_cancel: None,
            checkpoint_reconnect_task: None,
            switch_backend_in_flight: false,
            switch_backend_cancel: None,
            switch_backend_task: None,
            switch_backend_deadline: None,
            pending_release_runtimes: HashSet::new(),
            background_release_tasks: Vec::new(),
            last_colab_cleanup: None,
            drive_sync_in_flight: false,
            drive_sync_operation_id: None,
            last_drive_pull_outcome: None,
            guided: AgentState::default(),
            review_outcomes: ReviewOutcomeStore::default(),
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
            for cleanup in self.in_flight_remote_capture_cleanups.values() {
                next_deadline = Some(match next_deadline {
                    Some(current) => current.min(cleanup.deadline),
                    None => cleanup.deadline,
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
                Ok(Message::Request(request, response, sent, deadline)) => {
                    self.handle_request_message_with_deadline(request, response, sent, deadline);
                    if !self.stop {
                        self.advance();
                    }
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
                    let expired = self.expire_worker_rpcs();
                    if expired || self.branch.waiting {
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
            if !self.stop {
                self.publish_branch_changes();
                if self.expire_worker_rpcs() {
                    self.advance();
                }
            }
        }
        self.finish_shutdown(commands, SHUTDOWN_FORWARDER_DRAIN_TIMEOUT);
    }

    fn drain_shutdown_messages(&mut self, commands: &Receiver<Message>, idle_timeout: Duration) {
        let mut idle_since: Option<Instant> = None;
        loop {
            let has_retiring = !self.retiring_workers.is_empty();
            let has_bg = self
                .switch_backend_task
                .as_ref()
                .is_some_and(|handle| !handle.is_finished())
                || self
                    .checkpoint_reconnect_task
                    .as_ref()
                    .is_some_and(|handle| !handle.is_finished())
                || self
                    .background_release_tasks
                    .iter()
                    .any(|handle| !handle.is_finished());
            if !has_retiring && !has_bg {
                break;
            }
            match commands.recv_timeout(Duration::from_millis(25)) {
                Ok(msg) => {
                    idle_since = None;
                    self.handle_shutdown_message(msg);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !has_bg {
                        let since = *idle_since.get_or_insert_with(Instant::now);
                        if since.elapsed() >= idle_timeout {
                            break;
                        }
                    } else {
                        idle_since = None;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        while let Ok(msg) = commands.try_recv() {
            self.handle_shutdown_message(msg);
        }
    }

    fn handle_shutdown_message(&mut self, msg: Message) {
        match msg {
            Message::Worker(generation, event) => self.on_worker(generation, event),
            Message::Async(result) => self.on_async(*result),
            Message::Request(_, response, _, _) => {
                let _ = response.send(Reply::Error {
                    cause: None,
                    code: "conflict".into(),
                    message: "session is closing".into(),
                });
            }
            Message::Detach(_)
            | Message::Subscribe { .. }
            | Message::ReadStream { .. }
            | Message::Unsubscribe(_) => {}
        }
    }

    fn finish_shutdown(&mut self, commands: Receiver<Message>, idle_timeout: Duration) {
        self.stop = true;
        // Close admission, cancel background tasks, drop the in-memory branch lease, reap the
        // active worker, and fail pending RPCs in memory ONLY (preserving dispatched deletion and
        // capture request IDs so queued receipts are drained below before any catalog/queue lock!).
        self.close_admission_and_stop_worker_for_shutdown();
        // Keep draining incoming worker/async messages while retiring workers exit AND their
        // forwarders close so queued late checkpoint capture/deletion receipts and reconnect tasks
        // are processed before final reconciliation and persistence!
        self.drain_shutdown_messages(&commands, idle_timeout);
        self.join_background_tasks();
        // Now that the active worker AND all retiring workers have exited (closing every worker
        // event sender), explicitly join ALL retained worker event-forwarding threads and drain
        // every remaining message from `commands` BEFORE final cleanup reconciliation/persistence
        // so delayed deletion receipts arriving after `idle_timeout` are never discarded!
        for (_, handle) in std::mem::take(&mut self.worker_forwarder_handles) {
            let _ = handle.join();
        }
        while let Ok(msg) = commands.try_recv() {
            self.handle_shutdown_message(msg);
        }
        self.join_background_tasks();
        while let Ok(msg) = commands.try_recv() {
            self.handle_shutdown_message(msg);
        }
        drop(commands);
        // Perform all blocking queue maintenance, catalog reconciliation, and cleanup persistence
        // AFTER `Reply::Ok` has been sent and all background/worker tasks have exited.
        if let Err(error) = self.branch.cleanup_queue_for_shutdown(&self.config) {
            self.branch.report(error);
        }
        self.retiring_workers.clear();
        self.active_worker_forwarders.clear();
        self.reconcile_expired_checkpoints(None);
        self.persist_unresolved_remote_capture_cleanups();
        let _ = self
            .branch
            .reconcile_unresolved_deletes(&self.config.root, &self.config.id, None);
    }

    pub(in crate::session) fn retire_uninstalled_worker(&mut self, worker: Worker) {
        self.spawn_tracked_background_task(move || {
            drop(worker);
        });
    }

    fn spawn_tracked_background_task(&mut self, task: impl FnOnce() + Send + 'static) {
        self.background_release_tasks
            .retain(|handle| !handle.is_finished());
        self.background_release_tasks.push(thread::spawn(task));
    }

    fn join_background_tasks(&mut self) {
        if let Some(cancel) = self.switch_backend_cancel.take() {
            cancel.store(true, Ordering::SeqCst);
        }
        if let Some(cancel) = self.checkpoint_reconnect_cancel.take() {
            cancel.store(true, Ordering::SeqCst);
        }
        if let Some(handle) = self.switch_backend_task.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.checkpoint_reconnect_task.take() {
            let _ = handle.join();
        }
        for handle in std::mem::take(&mut self.background_release_tasks) {
            let _ = handle.join();
        }
    }

    fn record_highest_revision(&mut self, id: &str, rev: u64) {
        let entry = self
            .highest_cell_revisions
            .entry(id.to_owned())
            .or_insert(rev);
        if rev > *entry {
            *entry = rev;
        }
    }

    fn record_all_current_revisions(&mut self) {
        for (id, &rev) in &self.revisions {
            let entry = self.highest_cell_revisions.entry(id.clone()).or_insert(rev);
            if rev > *entry {
                *entry = rev;
            }
        }
        for cell in &self.notebook.cells {
            if let Some(res_rev) = cell.result_revision() {
                let entry = self
                    .highest_cell_revisions
                    .entry(cell.id.clone())
                    .or_insert(res_rev);
                if res_rev > *entry {
                    *entry = res_rev;
                }
            }
        }
    }

    fn bump_revision_value(&self, id: &str, current: u64) -> Result<u64, Fault> {
        let retained_result = self
            .notebook
            .cells
            .iter()
            .find(|cell| cell.id == id)
            .and_then(StoredCell::result_revision)
            .unwrap_or(0);
        let floor = self
            .highest_cell_revisions
            .get(id)
            .copied()
            .unwrap_or(0)
            .max(current)
            .max(retained_result);
        floor
            .checked_add(1)
            .ok_or_else(|| Fault::conflict(format!("cell '{id}' revision reached u64::MAX")))
    }

    fn worker_init_in_flight(&self) -> bool {
        self.checkpoint_reconnect_in_flight || self.switch_backend_in_flight
    }

    fn pending_checkpoint_rpc_count(&self) -> usize {
        self.pending_worker_rpcs
            .values()
            .filter(|rpc| {
                matches!(
                    rpc.kind,
                    WorkerRpcKind::CheckpointCapture(_)
                        | WorkerRpcKind::CheckpointDownload { .. }
                        | WorkerRpcKind::CheckpointDelete { .. }
                )
            })
            .count()
    }

    fn ensure_expired_checkpoint_capacity(&self) -> Result<(), Fault> {
        if self.expired_checkpoints.len() + self.pending_checkpoint_rpc_count()
            >= MAX_EXPIRED_CHECKPOINTS
        {
            return Err(Fault::conflict(
                "Too many timed-out checkpoint operations awaiting cleanup; restart the runtime or wait for cleanup to complete.",
            ));
        }
        Ok(())
    }

    fn has_live_delete_rpc_for(&self, checkpoint_id: &str) -> bool {
        self.pending_worker_rpcs.values().any(|rpc| {
            matches!(
                &rpc.kind,
                WorkerRpcKind::CheckpointDelete { checkpoint_id: id } if id == checkpoint_id
            )
        }) || self.expired_checkpoints.values().any(|op| {
            matches!(
                op,
                ExpiredCheckpointOp::Delete {
                    checkpoint_id: id,
                    worker_generation,
                    ..
                } if id == checkpoint_id && *worker_generation == self.worker_generation
            )
        })
    }

    fn clear_expired_delete_for(&mut self, checkpoint_id: &str) {
        self.expired_checkpoints.retain(|_, op| {
            !matches!(
                op,
                ExpiredCheckpointOp::Delete { checkpoint_id: id, .. } if id == checkpoint_id
            )
        });
    }

    #[cfg(test)]
    fn handle_request_message(
        &mut self,
        request: Envelope,
        response: SyncSender<Reply>,
        sent: Receiver<()>,
    ) {
        self.handle_request_message_with_deadline(request, response, sent, None);
    }

    fn handle_request_message_with_deadline(
        &mut self,
        request: Envelope,
        response: SyncSender<Reply>,
        sent: Receiver<()>,
        request_deadline: Option<Instant>,
    ) {
        if request.version != 1 || request.actor.len() > 256 {
            let _ = response.send(Reply::Error {
                cause: None,
                code: "invalid".into(),
                message: "unsupported protocol or actor".into(),
            });
            return;
        }
        if let Some(deferred) =
            self.try_defer_worker_rpc(&request.request, &request.actor, request_deadline)
        {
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
                            deadline: request_deadline.map_or_else(
                                || Instant::now() + timeout,
                                |d| d.min(Instant::now() + timeout),
                            ),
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
        let Some(response) = self.try_defer_async_request(
            &request.request,
            &request.actor,
            response,
            request_deadline,
        ) else {
            return;
        };
        let reply = self.request(request.request, &request.actor);
        if self.stop {
            // Close admission, signal cancellation of active/background jobs, release the branch
            // slot, and reap the active worker (bounded by worker `shutdown_timeout` <= 40s so
            // in-flight Colab exploration kernels are released cleanly before Stop returns) BEFORE
            // replying, while NEVER blocking `Request::Stop` behind long-running background Colab
            // allocations (`switch_backend_task`), catalog locks, or `drain_shutdown_messages` —
            // `Session::run()` immediately proceeds into `finish_shutdown()` to drain late
            // receipts, join background jobs, and persist cleanups before exit.
            self.close_admission_and_stop_worker_for_shutdown();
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
        request_deadline: Option<Instant>,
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
                if self.worker_init_in_flight() {
                    return Some(Err(Fault::conflict(
                        "Wait for the runtime reconnection or backend switch to finish.",
                    )));
                }
                if request_deadline.is_some_and(|d| Instant::now() >= d) {
                    return Some(Ok(DeferredWorkerRpc::Immediate(Box::new(
                        Reply::Variables(Vec::new()),
                    ))));
                }
                if self.branch.child()
                    && let Err(error) = self.ensure_worker_with_deadline(request_deadline)
                {
                    self.branch.report(&error);
                    return Some(Err(error.into()));
                }
                let Some(worker) = self.worker.as_ref().filter(|w| w.info().extended) else {
                    return Some(Ok(DeferredWorkerRpc::Fallthrough));
                };
                let now = Instant::now();
                let remaining = request_deadline.map_or(WORKER_RPC_TIMEOUT, |d| {
                    d.saturating_duration_since(now).min(WORKER_RPC_TIMEOUT)
                });
                if remaining.is_zero() {
                    return Some(Ok(DeferredWorkerRpc::Immediate(Box::new(
                        Reply::Variables(Vec::new()),
                    ))));
                }
                let timeout_ms = remaining.as_millis().min(u64::MAX as u128) as u64;
                let req_id = new_id();
                if worker
                    .inspect_vars_with_timeout(&req_id, Some(timeout_ms))
                    .is_err()
                {
                    return Some(Ok(DeferredWorkerRpc::Fallthrough));
                }
                Some(Ok(DeferredWorkerRpc::Pending {
                    request_id: req_id,
                    kind: WorkerRpcKind::Variables,
                    timeout: remaining,
                }))
            }
            Request::Complete {
                cell,
                line,
                col,
                source,
            } => {
                if self.worker_init_in_flight() {
                    return Some(Err(Fault::conflict(
                        "Wait for the runtime reconnection or backend switch to finish.",
                    )));
                }
                let Some(found) = self.notebook.cells.iter().find(|entry| &entry.id == cell) else {
                    return Some(Err(Fault::missing("cell not found")));
                };
                let code = source.as_deref().unwrap_or(&found.source).to_owned();
                let Some(worker) = self.worker.as_ref().filter(|w| w.info().extended) else {
                    return Some(Ok(DeferredWorkerRpc::Fallthrough));
                };
                let now = Instant::now();
                let remaining = request_deadline.map_or(WORKER_RPC_TIMEOUT, |d| {
                    d.saturating_duration_since(now).min(WORKER_RPC_TIMEOUT)
                });
                if remaining.is_zero() {
                    return Some(Ok(DeferredWorkerRpc::Immediate(Box::new(
                        Reply::Completions(Vec::new()),
                    ))));
                }
                let timeout_ms = remaining.as_millis().min(u64::MAX as u128) as u64;
                let req_id = new_id();
                if worker
                    .complete_with_timeout(&req_id, &code, *line, *col, Some(timeout_ms))
                    .is_err()
                {
                    return Some(Ok(DeferredWorkerRpc::Fallthrough));
                }
                Some(Ok(DeferredWorkerRpc::Pending {
                    request_id: req_id,
                    kind: WorkerRpcKind::Complete,
                    timeout: remaining,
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
                if self.worker_init_in_flight() {
                    return Some(Err(Fault::conflict(
                        "Wait for the runtime reconnection or backend switch to finish.",
                    )));
                }
                let spec = match config.worker_spec(self.backend.is_colab()) {
                    Ok(spec) => spec,
                    Err(err) => return Some(Err(Fault::invalid(format!("{err:#}")))),
                };
                if request_deadline.is_some_and(|d| Instant::now() >= d) {
                    return Some(Err(Fault {
                        cause: Some(ErrorCause::Disconnected),
                        code: "unavailable",
                        message: format!(
                            "schema introspection for '{}' timed out before dispatch",
                            config.name
                        ),
                    }));
                }
                if let Err(err) = self.ensure_worker_with_deadline(request_deadline) {
                    let timed_out = err
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == ErrorKind::TimedOut)
                        || request_deadline.is_some_and(|d| Instant::now() >= d)
                        || format!("{err:#}").contains("timed out");
                    if timed_out {
                        return Some(Err(Fault {
                            cause: Some(ErrorCause::Disconnected),
                            code: "unavailable",
                            message: format!(
                                "schema introspection for '{}' timed out during worker startup: {err:#}",
                                config.name
                            ),
                        }));
                    }
                    return Some(Err(Fault::invalid(format!("{err:#}"))));
                }
                let Some(worker) = self.worker.as_ref().filter(|w| w.info().extended) else {
                    return Some(Err(Fault::invalid(
                        "schema introspection requires an updated Python worker runtime",
                    )));
                };
                let now = Instant::now();
                let remaining = request_deadline.map_or(SCHEMA_RPC_TIMEOUT, |d| {
                    d.saturating_duration_since(now).min(SCHEMA_RPC_TIMEOUT)
                });
                if remaining.is_zero() {
                    return Some(Err(Fault {
                        cause: Some(ErrorCause::Disconnected),
                        code: "unavailable",
                        message: format!(
                            "schema introspection for '{}' timed out before dispatch",
                            config.name
                        ),
                    }));
                }
                let timeout_ms = remaining.as_millis().min(u64::MAX as u128) as u64;
                let req_id = new_id();
                if let Err(err) =
                    worker.introspect_schema_with_timeout(&req_id, Some(&spec), Some(timeout_ms))
                {
                    return Some(Err(Fault::invalid(format!("{err:#}"))));
                }
                Some(Ok(DeferredWorkerRpc::Pending {
                    request_id: req_id,
                    kind: WorkerRpcKind::IntrospectSchema {
                        connection: config.name,
                    },
                    timeout: remaining,
                }))
            }
            _ => None,
        }
    }

    fn expire_worker_rpcs(&mut self) -> bool {
        let now = Instant::now();
        let mut expired_any = false;
        if !self.pending_worker_rpcs.is_empty() {
            let expired: Vec<String> = self
                .pending_worker_rpcs
                .iter()
                .filter(|(_, pending)| now >= pending.deadline)
                .map(|(id, _)| id.clone())
                .collect();
            for id in expired {
                if let Some(pending) = self.pending_worker_rpcs.remove(&id) {
                    self.send_empty_worker_rpc(Some(&id), pending, true);
                    expired_any = true;
                }
            }
        }
        if !self.in_flight_remote_capture_cleanups.is_empty() {
            let expired_cleanups: Vec<String> = self
                .in_flight_remote_capture_cleanups
                .iter()
                .filter(|(_, cleanup)| now >= cleanup.deadline)
                .map(|(id, _)| id.clone())
                .collect();
            for req_id in expired_cleanups {
                if let Some(cleanup) = self.in_flight_remote_capture_cleanups.remove(&req_id)
                    && !self.is_remote_capture_cleanup_completed(
                        &cleanup.checkpoint_id,
                        &cleanup.runtime_name,
                        &cleanup.manifest_sha256,
                    )
                {
                    let checkpoint_id = cleanup.checkpoint_id.clone();
                    let runtime_name = cleanup.runtime_name.clone();
                    let manifest_sha256 = cleanup.manifest_sha256.clone();
                    if self.expired_remote_capture_cleanups.len() < MAX_EXPIRED_CHECKPOINTS {
                        self.expired_remote_capture_cleanups.insert(req_id, cleanup);
                    }
                    self.retain_unresolved_remote_capture_cleanup(UnresolvedRemoteCaptureCleanup {
                        checkpoint_id: checkpoint_id.clone(),
                        runtime_name: runtime_name.clone(),
                        manifest_sha256,
                    });
                    self.branch.report(format!(
                        "Deferred remote cleanup for timed-out checkpoint {checkpoint_id} on Colab runtime {runtime_name} timed out waiting for confirmation; retained for retry."
                    ));
                    expired_any = true;
                }
            }
        }
        expired_any
    }

    fn fail_pending_worker_rpcs(&mut self) {
        for (id, pending) in std::mem::take(&mut self.pending_worker_rpcs) {
            self.send_empty_worker_rpc(Some(&id), pending, false);
        }
    }

    fn has_checkpoint_in_flight(&self) -> bool {
        self.checkpoint_probe_in_flight
            || self.checkpoint_reconnect_in_flight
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
        request_deadline: Option<Instant>,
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
                let deadline =
                    request_deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(155));
                thread::spawn(move || {
                    let reply = match crate::colab::upload_file_with_deadline(
                        py_hint.as_deref(),
                        &runtime_name,
                        &local_path,
                        &remote_path,
                        deadline,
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
                let deadline =
                    request_deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(155));
                thread::spawn(move || {
                    let reply = match crate::colab::download_file_with_deadline(
                        py_hint.as_deref(),
                        &runtime_name,
                        &remote_path,
                        &local_path,
                        deadline,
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
                expected_revision,
                expected_draft_generation,
                expected_file_id,
                operation_id,
            } => {
                let op_id = operation_id
                    .as_deref()
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
                let record_rejected_pull = |session: &mut Self, op_id: &Option<String>| {
                    if *pull
                        && !session.drive_sync_in_flight
                        && let Some(id) = op_id
                    {
                        session.last_drive_pull_outcome = Some(DrivePullCompletion {
                            operation_id: id.clone(),
                            committed: false,
                        });
                    }
                };
                if self.recovery.is_some() {
                    record_rejected_pull(self, &op_id);
                    send_fault(
                        response,
                        Fault::conflict("resolve pending notebook recovery before making changes"),
                    );
                    return None;
                }
                if let Err(fault) = self.require_not_reopen_required() {
                    record_rejected_pull(self, &op_id);
                    send_fault(response, fault);
                    return None;
                }
                if let Err(fault) = self.guard_inherited(inner) {
                    record_rejected_pull(self, &op_id);
                    send_fault(response, fault);
                    return None;
                }
                if self.drive_sync_in_flight
                    || self.switch_backend_in_flight
                    || self.has_checkpoint_in_flight()
                {
                    record_rejected_pull(self, &op_id);
                    send_fault(
                        response,
                        Fault::conflict(
                            "wait for the in-flight sync, backend switch, or checkpoint operation to finish",
                        ),
                    );
                    return None;
                }
                let Some(path) = self.config.path.clone() else {
                    record_rejected_pull(self, &op_id);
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
                    if let Err(fault) = self.verify_drive_pull_expectations(
                        *expected_revision,
                        *expected_draft_generation,
                    ) {
                        record_rejected_pull(self, &op_id);
                        send_fault(response, fault);
                        return None;
                    }
                    if let Some(expected_id) = expected_file_id.as_deref()
                        && let Err(error) =
                            crate::drive::verify_expected_file_id(&path, expected_id)
                    {
                        record_rejected_pull(self, &op_id);
                        let fault = Fault::from(error);
                        self.refresh_drive_link_after_failure(&path, actor, &fault.message, false);
                        send_fault(response, fault);
                        return None;
                    }
                    if let Err(fault) = self.ensure_drive_pull_safe(&path, discard_local, actor) {
                        record_rejected_pull(self, &op_id);
                        send_fault(response, fault);
                        return None;
                    }
                    let expected_revision = expected_revision.unwrap_or(self.revision);
                    let expected_file_hash = self.file_hash.clone();
                    let expected_draft_generation =
                        expected_draft_generation.unwrap_or(self.draft_generation);
                    let expected_file_id = expected_file_id.clone();
                    self.drive_sync_in_flight = true;
                    self.drive_sync_operation_id = op_id;
                    self.emit("drive_sync_started", None, Some(actor), None);
                    thread::spawn(move || {
                        let result = crate::drive::stage_drive_pull_with_expected_file_id(
                            py_hint.as_deref(),
                            &path,
                            discard_local,
                            expected_file_id.as_deref(),
                        );
                        let _ = commands.send(Message::Async(Box::new(AsyncResult::DrivePull {
                            actor: actor_owned,
                            path,
                            discard_local,
                            expected_revision,
                            expected_file_hash,
                            expected_draft_generation,
                            result,
                            respond: response,
                        })));
                    });
                } else {
                    if let Some(expected_id) = expected_file_id.as_deref()
                        && let Err(error) =
                            crate::drive::verify_expected_file_id(&path, expected_id)
                    {
                        let fault = Fault::from(error);
                        self.refresh_drive_link_after_failure(&path, actor, &fault.message, false);
                        send_fault(response, fault);
                        return None;
                    }
                    if self.revision != self.saved
                        && let Err(fault) = self.save(self.revision, None, false, false, actor)
                    {
                        send_fault(response, fault);
                        return None;
                    }
                    // Snapshot file bytes & SHA-256 synchronously BEFORE spawning upload, verifying
                    // `expected_file_id` against the captured manifest BEFORE contacting Drive
                    // (for BOTH `force = true` and `force = false`)!
                    let staged = match crate::drive::stage_drive_push_with_expected_file_id(
                        &path,
                        expected_file_id.as_deref(),
                    ) {
                        Ok(staged) => staged,
                        Err(error) => {
                            let fault = Fault::from(error);
                            self.refresh_drive_link_after_failure(
                                &path,
                                actor,
                                &fault.message,
                                false,
                            );
                            send_fault(response, fault);
                            return None;
                        }
                    };
                    let force = *force;
                    self.drive_sync_in_flight = true;
                    self.drive_sync_operation_id = op_id;
                    self.emit("drive_sync_started", None, Some(actor), None);
                    thread::spawn(move || {
                        let result =
                            crate::drive::execute_drive_push(py_hint.as_deref(), staged, force);
                        let _ = commands.send(Message::Async(Box::new(AsyncResult::DrivePush {
                            actor: actor_owned,
                            path,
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
                if let Err(fault) = self.require_not_reopen_required() {
                    send_fault(response, fault);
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
                if let crate::colab::KernelTarget::ColabExisting { runtime_name } = target {
                    match crate::colab::validate_runtime_name(runtime_name) {
                        Err(error) => {
                            send_fault(response, Fault::invalid(format!("{error:#}")));
                            return None;
                        }
                        Ok(normalized) => {
                            if self.pending_release_runtimes.contains(&normalized) {
                                send_fault(
                                    response,
                                    Fault::conflict(format!(
                                        "Colab runtime {normalized} is currently being released in the background; wait for cleanup to finish before reattaching."
                                    )),
                                );
                                return None;
                            }
                        }
                    }
                }
                let switch_timeout = match target {
                    crate::colab::KernelTarget::ColabNew { .. } => BACKEND_SWITCH_COLAB_NEW_TIMEOUT,
                    crate::colab::KernelTarget::ColabExisting { .. } => {
                        BACKEND_SWITCH_COLAB_EXISTING_TIMEOUT
                    }
                    crate::colab::KernelTarget::Sandbox => BACKEND_SWITCH_SANDBOX_TIMEOUT,
                    crate::colab::KernelTarget::Local { .. } => unreachable!(),
                };
                let deadline = request_deadline.unwrap_or_else(|| Instant::now() + switch_timeout);
                let cancel = Arc::new(AtomicBool::new(false));
                let thread_cancel = cancel.clone();
                let python_verified = self.python_verified;
                let explicit_python = self.config.explicit_python.clone();
                let initial_python = self.config.python.clone();
                let cwd = self.config.cwd.clone();
                let child = self.branch.child();
                let current_runtime = self.backend.runtime_name().map(str::to_owned);
                let target = target.clone();
                let commands = self.commands.clone();
                let actor_owned = actor.to_owned();
                self.switch_backend_in_flight = true;
                self.switch_backend_cancel = Some(cancel);
                self.switch_backend_deadline = Some(deadline);
                let handle = thread::spawn(move || {
                    let mut deferred_cleanup: Option<(
                        Option<Worker>,
                        Option<crate::colab::OwnedColabAllocation>,
                    )> = None;
                    let result = (|| -> Result<PreparedBackendSwitch> {
                        let (python, discovered_python) = if python_verified {
                            (initial_python, None)
                        } else {
                            let (version, resolved) = client::resolve_python_with_version_deadline(
                                explicit_python.as_deref(),
                                &cwd,
                                deadline,
                            )?;
                            (resolved.clone(), Some((version, resolved)))
                        };
                        let py_hint_owned =
                            (!python.as_os_str().is_empty()).then_some(python.clone());
                        let py_hint = py_hint_owned.as_deref();
                        let handle_failed_allocation =
                            |owned: crate::colab::OwnedColabAllocation,
                             error: anyhow::Error,
                             deferred_cleanup: &mut Option<(
                                Option<Worker>,
                                Option<crate::colab::OwnedColabAllocation>,
                            )>|
                             -> anyhow::Error {
                                // Defer cleanup whenever ownership is unconfirmed (to emit the
                                // skipped-deletion outcome cleanly) OR whenever remaining budget
                                // is below deletion_timeout (45s) + reply_margin (5s) so the
                                // failure receipt is ALWAYS sent within the request deadline!
                                if !owned.is_created()
                                    || should_defer_colab_cleanup(deadline, Instant::now())
                                {
                                    *deferred_cleanup = Some((None, Some(owned)));
                                    error
                                } else {
                                    let sync_delete_deadline = deadline
                                        .checked_sub(COLAB_CLEANUP_REPLY_MARGIN)
                                        .unwrap_or(deadline);
                                    owned.startup_failed_with_deadline(error, sync_delete_deadline)
                                }
                            };
                        let mut allocation: Option<crate::colab::OwnedColabAllocation> = None;
                        let next_backend = match target {
                            crate::colab::KernelTarget::Sandbox => {
                                crate::colab::KernelBackend::Sandbox
                            }
                            crate::colab::KernelTarget::ColabExisting { runtime_name } => {
                                let remaining = deadline.saturating_duration_since(Instant::now());
                                ensure!(
                                    !remaining.is_zero(),
                                    "backend switch timed out after {switch_timeout:?}"
                                );
                                let phase_deadline =
                                    Instant::now() + remaining.min(Duration::from_secs(45));
                                let rt = crate::colab::get_runtime_with_deadline(
                                    py_hint,
                                    &runtime_name,
                                    phase_deadline.min(deadline),
                                    switch_timeout,
                                )?;
                                rt.to_backend()
                            }
                            crate::colab::KernelTarget::ColabNew {
                                variant,
                                accelerator,
                                shape,
                            } => {
                                let remaining = deadline.saturating_duration_since(Instant::now());
                                ensure!(
                                    !remaining.is_zero(),
                                    "backend switch timed out after {switch_timeout:?}"
                                );
                                let spec = crate::colab::ColabRuntimeSpec {
                                    variant,
                                    accelerator,
                                    shape,
                                };
                                let phase_deadline =
                                    Instant::now() + remaining.min(Duration::from_secs(120));
                                let (rt, requested) =
                                    match crate::colab::allocate_runtime_with_deadline(
                                        py_hint,
                                        &spec,
                                        current_runtime.as_deref(),
                                        phase_deadline.min(deadline),
                                        switch_timeout,
                                    ) {
                                        Ok(pair) => pair,
                                        Err(alloc_err) => {
                                            if let Some(owned) = alloc_err.allocation {
                                                if thread_cancel.load(Ordering::SeqCst) {
                                                    let _ = owned.release();
                                                    anyhow::bail!("session is closing");
                                                }
                                                return Err(handle_failed_allocation(
                                                    owned,
                                                    alloc_err.error,
                                                    &mut deferred_cleanup,
                                                ));
                                            }
                                            return Err(alloc_err.error);
                                        }
                                    };
                                allocation = Some(crate::colab::OwnedColabAllocation::new(
                                    requested,
                                    py_hint_owned.clone(),
                                ));
                                rt.to_backend()
                            }
                            crate::colab::KernelTarget::Local { .. } => unreachable!(),
                        };
                        if thread_cancel.load(Ordering::SeqCst) {
                            if let Some(owned) = allocation {
                                let _ = owned.release();
                            }
                            anyhow::bail!("session is closing");
                        }
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            if let Some(owned) = allocation.take() {
                                deferred_cleanup = Some((None, Some(owned)));
                            }
                            anyhow::bail!("backend switch timed out after {switch_timeout:?}");
                        }
                        let (tx, rx) = mpsc::channel();
                        let worker = match Worker::launch_with_deadline(
                            &python,
                            &cwd,
                            &next_backend,
                            false,
                            child,
                            deadline,
                            tx,
                        ) {
                            Ok(worker) => worker,
                            Err(error) => {
                                if let Some(owned) = allocation.take() {
                                    return Err(handle_failed_allocation(
                                        owned,
                                        error,
                                        &mut deferred_cleanup,
                                    ));
                                }
                                return Err(error);
                            }
                        };
                        if thread_cancel.load(Ordering::SeqCst) {
                            drop(worker);
                            if let Some(owned) = allocation {
                                let _ = owned.release();
                            }
                            anyhow::bail!("session is closing");
                        }
                        if Instant::now() >= deadline {
                            deferred_cleanup = Some((Some(worker), allocation.take()));
                            anyhow::bail!("backend switch timed out after {switch_timeout:?}");
                        }
                        Ok(PreparedBackendSwitch {
                            backend: next_backend,
                            worker,
                            rx,
                            allocation,
                            discovered_python,
                        })
                    })();
                    // If `commands.send` fails because the session exited, dropping the returned
                    // `AsyncResult::BackendSwitched` drops `worker` and then `OwnedColabAllocation`,
                    // releasing any confirmed new Colab runtime automatically.
                    let _ = commands.send(Message::Async(Box::new(AsyncResult::BackendSwitched {
                        actor: actor_owned,
                        deadline,
                        result,
                        deferred_cleanup,
                        respond: response,
                    })));
                });
                self.switch_backend_task = Some(handle);
                None
            }
            Request::Branch { action } => {
                let op_deadline =
                    request_deadline.unwrap_or_else(|| Instant::now() + CHECKPOINT_OP_TIMEOUT);
                match self.start_deferred_branch_op(action, actor, op_deadline) {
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
                                deadline: op_deadline.min(Instant::now() + timeout),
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
                            let probe_deadline = op_deadline
                                .min(Instant::now() + crate::colab::COLAB_FAST_API_TIMEOUT);
                            let result = crate::colab::probe_runtime_with_deadline(
                                py_hint.as_deref(),
                                &runtime_name,
                                probe_deadline,
                                crate::colab::COLAB_FAST_API_TIMEOUT,
                            );
                            let _ = commands.send(Message::Async(Box::new(
                                AsyncResult::ColabCheckpointDeleteProbe {
                                    checkpoint_id,
                                    runtime_name,
                                    deadline: op_deadline,
                                    result,
                                    respond: response,
                                },
                            )));
                        });
                        None
                    }
                    Ok(Some(branches::DeferredBranchOp::ReconnectWorker(reconnect))) => {
                        let branches::checkpoints::ReconnectWorkerOp {
                            action,
                            backend,
                            python,
                            cwd,
                            child,
                            restart,
                            expected_generation,
                            restore_inputs,
                        } = *reconnect;
                        let cancel = Arc::new(AtomicBool::new(false));
                        let thread_cancel = cancel.clone();
                        self.checkpoint_reconnect_in_flight = true;
                        self.checkpoint_reconnect_cancel = Some(cancel);
                        let commands = self.commands.clone();
                        let handle = thread::spawn(move || {
                            let (tx, rx) = mpsc::channel();
                            let expected_backend = backend.clone();
                            let (outcome, colab_probe) = if thread_cancel.load(Ordering::SeqCst) {
                                (
                                    branches::ReconnectWorkerOutcome::LaunchFailed(
                                        anyhow::anyhow!("session is closing"),
                                    ),
                                    None,
                                )
                            } else {
                                match Worker::launch_with_deadline(
                                    &python,
                                    &cwd,
                                    &backend,
                                    restart,
                                    child,
                                    op_deadline,
                                    tx,
                                ) {
                                    Ok(worker) => {
                                        if thread_cancel.load(Ordering::SeqCst) {
                                            drop(worker);
                                            (
                                                branches::ReconnectWorkerOutcome::LaunchFailed(
                                                    anyhow::anyhow!("session is closing"),
                                                ),
                                                None,
                                            )
                                        } else if let Some((data_dir, point_id, manifest)) =
                                            restore_inputs
                                        {
                                            match worker.checkpoint_with_deadline(
                                                &data_dir,
                                                &point_id,
                                                crate::worker::CheckpointCommand::Restore {
                                                    manifest_sha256: &manifest,
                                                },
                                                op_deadline,
                                            ) {
                                                Ok(_) => {
                                                    if thread_cancel.load(Ordering::SeqCst) {
                                                        drop(worker);
                                                        (
                                                            branches::ReconnectWorkerOutcome::LaunchFailed(
                                                                anyhow::anyhow!("session is closing"),
                                                            ),
                                                            None,
                                                        )
                                                    } else {
                                                        (
                                                            branches::ReconnectWorkerOutcome::Ready {
                                                                worker: Box::new(worker),
                                                                rx,
                                                                restored: true,
                                                            },
                                                            None,
                                                        )
                                                    }
                                                }
                                                Err(error) => (
                                                    branches::ReconnectWorkerOutcome::RestoreFailed {
                                                        error: error.context(
                                                            "Could not restore saved inputs. Check the runtime, packages and available storage. No cells were replayed.",
                                                        ),
                                                        worker: Some(Box::new(worker)),
                                                    },
                                                    None,
                                                ),
                                            }
                                        } else {
                                            (
                                                branches::ReconnectWorkerOutcome::Ready {
                                                    worker: Box::new(worker),
                                                    rx,
                                                    restored: false,
                                                },
                                                None,
                                            )
                                        }
                                    }
                                    Err(error) => {
                                        let probe = if !thread_cancel.load(Ordering::SeqCst)
                                            && Instant::now() < op_deadline
                                        {
                                            match &action {
                                                branches::PendingReconnectCheckpoint::Delete {
                                                    runtime_name,
                                                    py_hint,
                                                    ..
                                                } => {
                                                    let probe_deadline = op_deadline.min(
                                                        Instant::now()
                                                            + crate::colab::COLAB_FAST_API_TIMEOUT,
                                                    );
                                                    Some(crate::colab::probe_runtime_with_deadline(
                                                        py_hint.as_deref(),
                                                        runtime_name,
                                                        probe_deadline,
                                                        crate::colab::COLAB_FAST_API_TIMEOUT,
                                                    ))
                                                }
                                                _ => None,
                                            }
                                        } else {
                                            None
                                        };
                                        (
                                            branches::ReconnectWorkerOutcome::LaunchFailed(error),
                                            probe,
                                        )
                                    }
                                }
                            };
                            let _ = commands.send(Message::Async(Box::new(
                                AsyncResult::CheckpointWorkerReconnected {
                                    action,
                                    expected_generation,
                                    expected_backend,
                                    deadline: op_deadline,
                                    outcome,
                                    colab_probe,
                                    respond: response,
                                },
                            )));
                        });
                        self.checkpoint_reconnect_task = Some(handle);
                        None
                    }
                    Err(fault) => {
                        send_fault(response, fault);
                        None
                    }
                }
            }
            Request::ResolveReview { id, decision } => {
                let op_deadline =
                    request_deadline.unwrap_or_else(|| Instant::now() + CHECKPOINT_OP_TIMEOUT);
                match self.try_defer_resolve_review(id, *decision, actor, op_deadline) {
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
                                deadline: op_deadline.min(Instant::now() + timeout),
                            },
                        );
                        None
                    }
                    Ok(Some(branches::DeferredBranchOp::Immediate(reply))) => {
                        let _ = response.send(*reply);
                        None
                    }
                    Ok(Some(
                        branches::DeferredBranchOp::SpawnColabDeleteProbe { .. }
                        | branches::DeferredBranchOp::ReconnectWorker(_),
                    )) => Some(response),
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
                expected_draft_generation,
                result,
                respond,
            } => {
                self.drive_sync_in_flight = false;
                let op_id = self.drive_sync_operation_id.take();
                let outcome = (|| -> Response {
                    let staged = result?;
                    if self.stop {
                        return Err(Fault::conflict("session is closing"));
                    }
                    if self.recovery.is_some() {
                        return Err(Fault::conflict(
                            "resolve pending notebook recovery before making changes",
                        ));
                    }
                    self.require_not_reopen_required()?;
                    if self.config.path.as_ref() != Some(&path)
                        || self.revision != expected_revision
                        || self.file_hash != expected_file_hash
                        || self.draft_generation != expected_draft_generation
                    {
                        return Err(Fault::conflict(
                            "notebook or drafts changed while pulling from Google Drive; pull cancelled without overwriting local changes",
                        ));
                    }
                    self.ensure_drive_pull_safe(&path, discard_local, &actor)?;
                    let bumped_revisions =
                        self.compute_drive_pull_revisions(staged.parsed_notebook())?;
                    let committed = crate::drive::commit_drive_pull_checked_with_revisions(
                        staged,
                        discard_local,
                        &bumped_revisions,
                        self.file_hash.as_deref(),
                    )?;
                    if let Some(id) = op_id.clone() {
                        self.last_drive_pull_outcome = Some(DrivePullCompletion {
                            operation_id: id,
                            committed: true,
                        });
                    }
                    self.finish_committed_drive_pull(committed, &actor)
                })();
                let reply = match outcome {
                    Ok(reply) => reply,
                    Err(fault) => {
                        if let Some(id) = op_id {
                            self.last_drive_pull_outcome = Some(DrivePullCompletion {
                                operation_id: id,
                                committed: false,
                            });
                        }
                        self.refresh_drive_link_after_failure(&path, &actor, &fault.message, true);
                        Reply::Error {
                            cause: fault.cause,
                            code: fault.code.into(),
                            message: fault.message,
                        }
                    }
                };
                let _ = respond.send(reply);
            }
            AsyncResult::DrivePush {
                actor,
                path,
                result,
                respond,
            } => {
                self.drive_sync_in_flight = false;
                self.drive_sync_operation_id = None;
                let reply = match result {
                    Ok(mut outcome) => {
                        if self.config.path.as_ref() == Some(&path) {
                            let refreshed =
                                crate::drive::status_for_path(&path, self.revision != self.saved)
                                    .unwrap_or_else(|| outcome.drive.clone());
                            outcome.drive = refreshed.clone();
                            self.drive = Some(refreshed);
                            self.emit("drive_synced", None, Some(&actor), None);
                            self.replay.invalidate();
                        } else {
                            // Save As changed path from A to B while A's push was in flight:
                            // do NOT attach A's Drive metadata to B, but ALWAYS emit a
                            // state-change event so subscribers observe `drive_sync_in_flight: false`
                            // and `drive_sync_operation_id: None` for B!
                            self.emit("drive_sync_finished", None, Some(&actor), None);
                        }
                        Reply::DriveSynced(outcome)
                    }
                    Err(error) => {
                        let fault = Fault::from(error);
                        self.refresh_drive_link_after_failure(&path, &actor, &fault.message, true);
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
                deadline,
                result,
                deferred_cleanup,
                respond,
            } => {
                self.switch_backend_in_flight = false;
                self.switch_backend_cancel = None;
                self.switch_backend_deadline = None;
                self.switch_backend_task = None;
                match result {
                    Ok(mut prepared) => {
                        if self.stop {
                            drop(prepared.worker);
                            let message = if let Some(alloc) = prepared.allocation.take() {
                                let name = alloc.runtime_name().map(str::to_owned);
                                match alloc.release() {
                                    Ok(Some(deleted)) => format!(
                                        "session is closing; confirmed deletion of newly allocated Colab runtime {deleted}"
                                    ),
                                    Ok(None) => match name {
                                        Some(name) => format!(
                                            "session is closing. Colab returned runtime {name} without confirmation of a new allocation; automatic deletion was skipped because ownership was unconfirmed. Verify ownership with `turbobook colab runtimes` and stop it manually if needed with `turbobook colab stop {name}`."
                                        ),
                                        None => "session is closing".into(),
                                    },
                                    Err(cleanup) => match name {
                                        Some(name) => format!(
                                            "session is closing, and releasing Colab runtime {name} failed ({cleanup:#}). To stop it manually, run `turbobook colab stop {name}`."
                                        ),
                                        None => format!(
                                            "session is closing, and Colab runtime cleanup failed ({cleanup:#})."
                                        ),
                                    },
                                }
                            } else {
                                "session is closing".into()
                            };
                            let _ = respond.send(Reply::Error {
                                cause: None,
                                code: "conflict".into(),
                                message,
                            });
                        } else if Instant::now() >= deadline {
                            let alloc = prepared.allocation.take();
                            self.send_immediate_colab_timeout_and_spawn_release(
                                &actor,
                                "backend switch timed out before installing the worker",
                                Some(prepared.worker),
                                alloc,
                                respond,
                            );
                        } else if let Some(rt_name) = prepared
                            .backend
                            .runtime_name()
                            .map(crate::colab::normalize_runtime_name)
                            .filter(|name| self.pending_release_runtimes.contains(name))
                        {
                            // Refuse installing a worker bound to a runtime currently undergoing
                            // background deletion; keep the in-flight release as the sole owner.
                            if let Some(mut alloc) = prepared.allocation.take() {
                                alloc.disarm();
                            }
                            let worker = prepared.worker;
                            self.spawn_tracked_background_task(move || {
                                drop(worker);
                            });
                            let _ = respond.send(Reply::Error {
                                cause: None,
                                code: "conflict".into(),
                                message: format!(
                                    "Colab runtime {rt_name} is currently being released in the background; wait for cleanup to finish before reattaching."
                                ),
                            });
                        } else {
                            if let Some((version, resolved)) = prepared.discovered_python.take() {
                                self.config.python = resolved;
                                self.python_version = Some(version);
                                self.python_verified = true;
                                let _ = self.persist_config();
                            }
                            let reply = self.finish_backend_switch_with_deadline(
                                prepared.backend,
                                Some((prepared.worker, Some(prepared.rx))),
                                &actor,
                                Some(deadline),
                            );
                            if let Some(mut alloc) = prepared.allocation.take() {
                                alloc.disarm();
                            }
                            let _ = respond.send(reply);
                        }
                    }
                    Err(error) => {
                        if let Some((worker, alloc)) = deferred_cleanup {
                            self.send_immediate_colab_timeout_and_spawn_release(
                                &actor,
                                &format!("{error:#}"),
                                worker,
                                alloc,
                                respond,
                            );
                        } else {
                            let fault = Fault::from(error);
                            let _ = respond.send(Reply::Error {
                                cause: fault.cause,
                                code: fault.code.into(),
                                message: fault.message,
                            });
                        }
                    }
                }
            }
            AsyncResult::ColabReleaseFinished {
                actor,
                runtime_name,
                result,
            } => {
                if let Some(ref name) = runtime_name {
                    self.pending_release_runtimes
                        .remove(&crate::colab::normalize_runtime_name(name));
                }
                match result {
                    Ok(Some(deleted)) => {
                        let detail = format!(
                            "Background cleanup confirmed deletion of timed-out Colab runtime {deleted}."
                        );
                        self.last_colab_cleanup = Some(detail.clone());
                        self.emit(
                            "colab_cleanup_completed",
                            None,
                            Some(&actor),
                            Some(Output {
                                kind: "stream".into(),
                                name: Some("stdout".into()),
                                text: Some(detail),
                                ..Default::default()
                            }),
                        );
                    }
                    Ok(None) => {
                        if let Some(name) = runtime_name {
                            let detail = format!(
                                "Automatic deletion of Colab runtime {name} was skipped because ownership was unconfirmed. Verify ownership with `turbobook colab runtimes` and, if you own it, stop it manually with `turbobook colab stop {name}`."
                            );
                            self.last_colab_cleanup = Some(detail.clone());
                            self.emit(
                                "colab_cleanup_skipped",
                                None,
                                Some(&actor),
                                Some(Output {
                                    kind: "stream".into(),
                                    name: Some("stderr".into()),
                                    text: Some(detail),
                                    ..Default::default()
                                }),
                            );
                        }
                    }
                    Err(cleanup) => {
                        let detail = match runtime_name {
                            Some(name) => format!(
                                "Background cleanup of Colab runtime {name} failed ({cleanup:#}). Runtime {name} may still be active; to stop it manually, run `turbobook colab stop {name}`."
                            ),
                            None => {
                                format!("Background Colab runtime cleanup failed ({cleanup:#}).")
                            }
                        };
                        self.last_colab_cleanup = Some(detail.clone());
                        self.emit(
                            "colab_cleanup_failed",
                            None,
                            Some(&actor),
                            Some(error_output(&detail)),
                        );
                    }
                }
            }
            AsyncResult::ColabCheckpointDeleteProbe {
                checkpoint_id,
                runtime_name,
                deadline,
                result,
                respond,
            } => {
                self.checkpoint_probe_in_flight = false;
                let reply = self.finish_colab_delete_probe_with_deadline(
                    &checkpoint_id,
                    &runtime_name,
                    result,
                    Some(deadline),
                );
                let _ = respond.send(reply);
            }
            AsyncResult::CheckpointWorkerReconnected {
                action,
                expected_generation,
                expected_backend,
                deadline,
                outcome,
                colab_probe,
                respond,
            } => {
                self.checkpoint_reconnect_in_flight = false;
                self.checkpoint_reconnect_cancel = None;
                if let Some(handle) = self.checkpoint_reconnect_task.take() {
                    self.background_release_tasks
                        .retain(|task| !task.is_finished());
                    self.background_release_tasks.push(handle);
                }
                self.finish_checkpoint_worker_reconnect(
                    action,
                    expected_generation,
                    expected_backend,
                    deadline,
                    outcome,
                    colab_probe,
                    respond,
                );
            }
            AsyncResult::OldWorkerExited { generation } => {
                let ready = if let Some(state) = self.retiring_workers.get_mut(&generation) {
                    state.process_exited = true;
                    state.process_exited && state.forwarder_closed
                } else {
                    true
                };
                if ready {
                    self.retiring_workers.remove(&generation);
                    self.reconcile_expired_checkpoints(Some(generation));
                }
            }
            AsyncResult::WorkerForwarderClosed { generation } => {
                self.active_worker_forwarders.remove(&generation);
                if let Some(handle) = self.worker_forwarder_handles.remove(&generation) {
                    self.background_release_tasks
                        .retain(|task| !task.is_finished());
                    self.background_release_tasks.push(handle);
                }
                let ready = if let Some(state) = self.retiring_workers.get_mut(&generation) {
                    state.forwarder_closed = true;
                    state.process_exited && state.forwarder_closed
                } else {
                    false
                };
                if ready {
                    self.retiring_workers.remove(&generation);
                    self.reconcile_expired_checkpoints(Some(generation));
                }
            }
        }
    }

    fn send_immediate_colab_timeout_and_spawn_release(
        &mut self,
        actor: &str,
        reason: &str,
        worker: Option<Worker>,
        mut alloc: Option<crate::colab::OwnedColabAllocation>,
        respond: SyncSender<Reply>,
    ) {
        let runtime_name = alloc
            .as_ref()
            .and_then(|a| a.runtime_name().map(crate::colab::normalize_runtime_name));
        let is_created = alloc
            .as_ref()
            .is_some_and(crate::colab::OwnedColabAllocation::is_created);
        match runtime_name.as_deref() {
            Some(name) if is_created => {
                let message = format!(
                    "{reason}; cleanup pending for newly allocated Colab runtime {name}. If cleanup fails or you need to stop it manually, run `turbobook colab stop {name}`."
                );
                // Track runtime name as undergoing background release BEFORE replying so a
                // concurrent `SwitchBackend(ColabExisting)` cannot reattach while deletion runs!
                self.pending_release_runtimes.insert(name.to_owned());
                // Reply IMMEDIATELY within the original client request deadline, before dropping
                // the worker or running remote deletion in the tracked background release task!
                let _ = respond.send(Reply::Error {
                    cause: None,
                    code: "session_error".into(),
                    message,
                });
                let commands = self.commands.clone();
                let actor_owned = actor.to_owned();
                let runtime_owned = runtime_name;
                self.spawn_tracked_background_task(move || {
                    drop(worker);
                    let result = match alloc {
                        Some(alloc) => alloc.release(),
                        None => Ok(None),
                    };
                    let _ = commands.send(Message::Async(Box::new(
                        AsyncResult::ColabReleaseFinished {
                            actor: actor_owned,
                            runtime_name: runtime_owned,
                            result,
                        },
                    )));
                });
            }
            Some(name) => {
                // Unconfirmed allocation (`created: false`): NEVER report `cleanup pending`
                // indefinitely! Immediately report skipped deletion, emit final outcome event,
                // and include manual verification & stop instructions.
                let message = format!(
                    "{reason}. Colab returned runtime {name} without confirmation of a new allocation; automatic deletion was skipped because ownership was unconfirmed. Verify ownership with `turbobook colab runtimes` and, if you own it, stop it manually with `turbobook colab stop {name}`."
                );
                if let Some(ref mut owned) = alloc {
                    owned.disarm();
                }
                let _ = respond.send(Reply::Error {
                    cause: None,
                    code: "session_error".into(),
                    message,
                });
                let detail = format!(
                    "Automatic deletion of Colab runtime {name} was skipped because ownership was unconfirmed. Verify ownership with `turbobook colab runtimes` and, if you own it, stop it manually with `turbobook colab stop {name}`."
                );
                self.last_colab_cleanup = Some(detail.clone());
                self.emit(
                    "colab_cleanup_skipped",
                    None,
                    Some(actor),
                    Some(Output {
                        kind: "stream".into(),
                        name: Some("stderr".into()),
                        text: Some(detail),
                        ..Default::default()
                    }),
                );
                if let Some(worker) = worker {
                    self.spawn_tracked_background_task(move || {
                        drop(worker);
                    });
                }
            }
            None => {
                let _ = respond.send(Reply::Error {
                    cause: None,
                    code: "session_error".into(),
                    message: format!("{reason}."),
                });
                if let Some(worker) = worker {
                    self.spawn_tracked_background_task(move || {
                        drop(worker);
                    });
                }
            }
        }
    }

    fn send_empty_worker_rpc(
        &mut self,
        request_id: Option<&str>,
        pending: PendingWorkerRpc,
        timed_out: bool,
    ) {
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
            WorkerRpcKind::CheckpointCapture(pending_capture) => {
                let worker_generation = self.worker_generation;
                let runtime_name = pending_capture
                    .backend
                    .runtime_name()
                    .map(crate::colab::normalize_runtime_name);
                if let Some(req_id) = request_id {
                    self.expired_checkpoints.insert(
                        req_id.to_owned(),
                        ExpiredCheckpointOp::Capture {
                            checkpoint_id: pending_capture.checkpoint_id.clone(),
                            backend: pending_capture.backend.clone(),
                            runtime_name,
                            worker_generation,
                            late_manifest_sha256: None,
                        },
                    );
                }
                self.fail_async_capture(
                    *pending_capture,
                    "checkpoint interrupted or worker unavailable".into(),
                )
            }
            WorkerRpcKind::CheckpointDownload { checkpoint_id } => {
                let worker_generation = self.worker_generation;
                if let Some(req_id) = request_id {
                    self.expired_checkpoints.insert(
                        req_id.to_owned(),
                        ExpiredCheckpointOp::Download {
                            checkpoint_id: checkpoint_id.clone(),
                            worker_generation,
                            deadline: pending.deadline,
                        },
                    );
                }
                self.fail_async_download(
                    &checkpoint_id,
                    "checkpoint download interrupted or worker unavailable".into(),
                    Some(pending.deadline),
                )
            }
            WorkerRpcKind::CheckpointDelete { checkpoint_id } => {
                let _ = timed_out;
                let worker_generation = self.worker_generation;
                if let Some(req_id) = request_id {
                    self.expired_checkpoints.insert(
                        req_id.to_owned(),
                        ExpiredCheckpointOp::Delete {
                            checkpoint_id: checkpoint_id.clone(),
                            worker_generation,
                            deadline: pending.deadline,
                        },
                    );
                }
                self.fail_async_delete_unresolved(
                    &checkpoint_id,
                    format!(
                        "checkpoint {checkpoint_id} deletion timed out or worker disconnected; checkpoint remains in an unresolved deleting state (blocking pin and branch) until confirmed by the worker, reconciled, or pruned with `--prune`"
                    ),
                    Some(pending.deadline),
                )
            }
        };
        self.complete_worker_rpc(pending.recipient, reply);
    }

    /// Fail all pending worker RPCs IN MEMORY ONLY during `Request::Stop` BEFORE sending
    /// `Reply::Ok` — NEVER acquiring `catalog.lock` (`family.lock`) or performing blocking disk
    /// maintenance, while preserving dispatched checkpoint capture/download/deletion request IDs
    /// so `finish_shutdown()` drains queued worker receipts and reconciles cleanup afterwards.
    fn fail_pending_worker_rpcs_for_shutdown(&mut self) {
        let worker_generation = self.worker_generation;
        for (req_id, pending) in std::mem::take(&mut self.pending_worker_rpcs) {
            let reply = match pending.kind {
                WorkerRpcKind::Exploration { creation } => {
                    if let Some(id) = creation {
                        self.guided.owners.remove(&id);
                    }
                    Reply::Error {
                        code: "unavailable".into(),
                        cause: Some(ErrorCause::Disconnected),
                        message: "session is closing".into(),
                    }
                }
                WorkerRpcKind::Variables => Reply::Variables(Vec::new()),
                WorkerRpcKind::Complete => Reply::Completions(Vec::new()),
                WorkerRpcKind::IntrospectSchema { connection } => Reply::Error {
                    code: "unavailable".into(),
                    message: format!(
                        "schema introspection for '{connection}' interrupted because session is closing"
                    ),
                    cause: Some(ErrorCause::Disconnected),
                },
                WorkerRpcKind::CheckpointCapture(pending_capture) => {
                    let runtime_name = pending_capture
                        .backend
                        .runtime_name()
                        .map(crate::colab::normalize_runtime_name);
                    self.expired_checkpoints.insert(
                        req_id,
                        ExpiredCheckpointOp::Capture {
                            checkpoint_id: pending_capture.checkpoint_id.clone(),
                            backend: pending_capture.backend.clone(),
                            runtime_name,
                            worker_generation,
                            late_manifest_sha256: None,
                        },
                    );
                    if let Some((review_id, reviewer)) = pending_capture.review {
                        self.finalize_deferred_branch_review(&review_id, &reviewer, false);
                    }
                    Reply::Error {
                        code: "unavailable".into(),
                        cause: Some(ErrorCause::Disconnected),
                        message: "checkpoint interrupted or worker unavailable".into(),
                    }
                }
                WorkerRpcKind::CheckpointDownload { checkpoint_id } => {
                    self.expired_checkpoints.insert(
                        req_id,
                        ExpiredCheckpointOp::Download {
                            checkpoint_id: checkpoint_id.clone(),
                            worker_generation,
                            deadline: pending.deadline,
                        },
                    );
                    self.branch.clear_active_point_op(&checkpoint_id);
                    self.branch.defer_download_clear(&checkpoint_id);
                    Reply::Error {
                        code: "unavailable".into(),
                        cause: Some(ErrorCause::Disconnected),
                        message: "checkpoint download interrupted or worker unavailable".into(),
                    }
                }
                WorkerRpcKind::CheckpointDelete { checkpoint_id } => {
                    self.expired_checkpoints.insert(
                        req_id,
                        ExpiredCheckpointOp::Delete {
                            checkpoint_id: checkpoint_id.clone(),
                            worker_generation,
                            deadline: pending.deadline,
                        },
                    );
                    self.branch.mark_unresolved_delete(&checkpoint_id);
                    Reply::Error {
                        code: "unavailable".into(),
                        cause: Some(ErrorCause::Disconnected),
                        message: format!(
                            "checkpoint {checkpoint_id} deletion interrupted because session is closing; remaining reconciliation deferred to shutdown"
                        ),
                    }
                }
            };
            self.complete_worker_rpc(pending.recipient, reply);
        }
    }

    fn complete_worker_rpc(&mut self, recipient: WorkerRpcRecipient, reply: Reply) {
        match recipient {
            WorkerRpcRecipient::Client(respond) => {
                let _ = respond.send(reply);
            }
            WorkerRpcRecipient::Review(id) => self.finish_review_data(&id, reply),
            WorkerRpcRecipient::MarkedCapture {
                run_id,
                actor,
                cell,
            } => {
                if let Reply::Error { message, .. } = reply {
                    let detail = format!("Marked checkpoint for cell {cell} failed: {message}");
                    self.branch.report(&detail);
                    self.record_event(
                        "checkpoint_failed",
                        Some(&run_id),
                        Some(actor),
                        Some(error_output(&detail)),
                        None,
                        None,
                    );
                }
            }
        }
    }

    /// Reconcile local expired checkpoint files for exited worker generations (or all generations
    /// when `max_generation` is `None` during shutdown after the worker has exited).
    /// Unresolved remote `Delete` entries stay tracked / blocking until confirmed or pruned.
    fn reconcile_expired_checkpoints(&mut self, max_generation: Option<u64>) {
        let ready_keys: Vec<String> = self
            .expired_checkpoints
            .iter()
            .filter(|(_, op)| {
                let worker_gen = op.worker_generation();
                !matches!(op, ExpiredCheckpointOp::Delete { .. })
                    && !self.retiring_workers.contains_key(&worker_gen)
                    && max_generation.is_none_or(|max_gen| worker_gen <= max_gen)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for key in ready_keys {
            if let Some(op) = self.expired_checkpoints.remove(&key) {
                match op {
                    ExpiredCheckpointOp::Capture {
                        checkpoint_id,
                        backend,
                        runtime_name,
                        late_manifest_sha256,
                        ..
                    } => {
                        self.cleanup_expired_capture(
                            &checkpoint_id,
                            &backend,
                            runtime_name.as_deref(),
                            late_manifest_sha256.as_deref(),
                        );
                    }
                    ExpiredCheckpointOp::Download { checkpoint_id, .. } => {
                        let download_deadline = max_generation.map(|_| Instant::now());
                        self.cleanup_expired_download_with_deadline(
                            &checkpoint_id,
                            download_deadline,
                        );
                    }
                    ExpiredCheckpointOp::Delete { .. } => unreachable!(),
                }
            }
        }
        // Drop `Delete` tracking keys from exited generations (no late reply can arrive from an
        // exited worker), while intentionally preserving `PendingOpKind::Deleting` /
        // `branch.unresolved_deletes` so pin & branch remain blocked until reconciled or pruned!
        self.expired_checkpoints.retain(|_, op| {
            let worker_gen = op.worker_generation();
            !(matches!(op, ExpiredCheckpointOp::Delete { .. })
                && !self.retiring_workers.contains_key(&worker_gen)
                && max_generation.is_none_or(|max_gen| worker_gen <= max_gen))
        });
        // Drop in-flight remote capture cleanup RPC tracking for exited worker generations while
        // ensuring each unconfirmed checkpoint remains retained in `unresolved_remote_capture_cleanups`.
        let exited_cleanup_reqs: Vec<String> = self
            .in_flight_remote_capture_cleanups
            .iter()
            .filter(|(_, cleanup)| {
                !self
                    .retiring_workers
                    .contains_key(&cleanup.worker_generation)
                    && max_generation.is_none_or(|max_gen| cleanup.worker_generation <= max_gen)
            })
            .map(|(req_id, _)| req_id.clone())
            .collect();
        for req_id in exited_cleanup_reqs {
            if let Some(cleanup) = self.in_flight_remote_capture_cleanups.remove(&req_id)
                && !self.is_remote_capture_cleanup_completed(
                    &cleanup.checkpoint_id,
                    &cleanup.runtime_name,
                    &cleanup.manifest_sha256,
                )
            {
                self.retain_unresolved_remote_capture_cleanup(UnresolvedRemoteCaptureCleanup {
                    checkpoint_id: cleanup.checkpoint_id,
                    runtime_name: cleanup.runtime_name,
                    manifest_sha256: cleanup.manifest_sha256,
                });
            }
        }
        let exited_expired_cleanup_reqs: Vec<String> = self
            .expired_remote_capture_cleanups
            .iter()
            .filter(|(_, cleanup)| {
                !self
                    .retiring_workers
                    .contains_key(&cleanup.worker_generation)
                    && max_generation.is_none_or(|max_gen| cleanup.worker_generation <= max_gen)
            })
            .map(|(req_id, _)| req_id.clone())
            .collect();
        for req_id in exited_expired_cleanup_reqs {
            if let Some(cleanup) = self.expired_remote_capture_cleanups.remove(&req_id)
                && !self.is_remote_capture_cleanup_completed(
                    &cleanup.checkpoint_id,
                    &cleanup.runtime_name,
                    &cleanup.manifest_sha256,
                )
            {
                self.retain_unresolved_remote_capture_cleanup(UnresolvedRemoteCaptureCleanup {
                    checkpoint_id: cleanup.checkpoint_id,
                    runtime_name: cleanup.runtime_name,
                    manifest_sha256: cleanup.manifest_sha256,
                });
            }
        }
    }

    fn close_admission_and_stop_worker_for_shutdown(&mut self) {
        if let Some(cancel) = &self.switch_backend_cancel {
            cancel.store(true, Ordering::SeqCst);
        }
        if let Some(cancel) = &self.checkpoint_reconnect_cancel {
            cancel.store(true, Ordering::SeqCst);
        }
        if self.active.is_some()
            && let Some(worker) = self.worker.as_ref()
        {
            let _ = worker.interrupt();
        }
        self.replay.close();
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
        // Release the OS lease file in memory immediately WITHOUT taking `queue.lock`;
        // `finish_shutdown()` performs blocking queue.lock cleanup AFTER `Reply::Ok`.
        self.branch.release_lease_nonblocking();
        // Terminate and reap the worker BEFORE replying to Stop or running expired-checkpoint
        // cleanup so in-flight Colab exploration kernels are cleanly released (within Stop's 50s
        // timeout) and the worker cannot write late checkpoint files afterwards. Fail pending
        // worker RPCs in memory ONLY (never blocking on `catalog.lock`), preserving dispatched
        // deletion/capture request IDs so `finish_shutdown()` drains queued receipts before
        // final reconciliation.
        let had_worker = self.worker.take().is_some();
        let active_gen = self.worker_generation;
        self.fail_pending_worker_rpcs_for_shutdown();
        if had_worker && self.active_worker_forwarders.contains(&active_gen) {
            self.retiring_workers.insert(
                active_gen,
                RetiringWorkerState {
                    process_exited: true,
                    forwarder_closed: false,
                },
            );
        }
        self.kernel_pid = None;
        self.kernel_rss_bytes = None;
        self.stdin_prompt = None;
    }

    #[cfg(test)]
    fn shutdown(&mut self) {
        self.close_admission_and_stop_worker_for_shutdown();
        if let Err(error) = self.branch.cleanup_queue_for_shutdown(&self.config) {
            self.branch.report(error);
        }
        let _ = self
            .branch
            .reconcile_unresolved_deletes(&self.config.root, &self.config.id, None);
        self.reconcile_expired_checkpoints(None);
        self.persist_unresolved_remote_capture_cleanups();
    }

    pub(super) fn require_not_reopen_required(&self) -> Result<(), Fault> {
        if let Some(reason) = &self.reopen_required {
            return Err(Fault::changed(ErrorCause::FileChanged, reason.clone()));
        }
        Ok(())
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

        if self.reopen_required.is_some()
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
                    | Request::WidgetUpdate { .. }
                    | Request::Resume { .. }
                    | Request::Resolve { .. }
                    | Request::Keep { .. }
                    | Request::Save { .. }
                    | Request::Draft { .. }
            )
        {
            self.require_not_reopen_required()?;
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
            Request::ReviewStatus { id } | Request::GetReview { id } => {
                return self.get_review(&id);
            }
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
                        | Request::GetRunState { .. }
                        | Request::GetReview { .. }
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
            Request::GetRunState { id } => match self.run_reply(&id) {
                Ok(reply) => reply,
                Err(mut fault) => {
                    if fault.code == "not_found" && fault.cause.is_none() {
                        fault.cause = Some(ErrorCause::NotFound);
                    }
                    return Err(fault);
                }
            },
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
                    let next_rev = self.bump_revision_value(&cell, revision)?;
                    let previous =
                        std::mem::replace(&mut self.notebook.cells[index].source, source);
                    self.revisions.insert(cell.clone(), next_rev);
                    self.notebook.cells[index].set_source_revision(next_rev);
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
                    self.record_highest_revision(&cell, next_rev);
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
                expected_revision,
                expected_draft_generation,
                expected_file_id,
                operation_id,
            } => self.drive_sync(
                force,
                pull,
                discard_local,
                expected_revision,
                expected_draft_generation,
                expected_file_id,
                operation_id,
                actor,
            )?,
            Request::ClearOutputs { cell } => self.clear_outputs(cell, actor)?,
            Request::RunRange {
                scope,
                cell,
                request_id,
                expected_cells,
            } => self.run_range(scope, cell, request_id, expected_cells, actor)?,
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
                expected_revision,
            } => self.set_sql_meta(id, connection, into, expected_revision, actor)?,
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
            Request::StdinReply {
                run,
                text,
                sequence,
            } => self.stdin_reply(run, text, sequence, actor)?,
            Request::WidgetUpdate {
                widget_id,
                value,
                client_id,
                sequence,
                kernel_generation,
            } => self.widget_update(
                widget_id,
                value,
                client_id,
                sequence,
                kernel_generation,
                actor,
            )?,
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
        self.draft_generation += 1;
        self.emit("draft_changed", None, Some(actor), None);
        Ok(())
    }

    fn insert(&mut self, source: String, index: usize) -> Cell {
        self.insert_kind(CellKind::Code, source, index)
    }

    fn insert_kind(&mut self, kind: CellKind, source: String, index: usize) -> Cell {
        let cell = StoredCell::new_with_kind(kind, source);
        self.revisions.insert(cell.id.clone(), 1);
        self.record_highest_revision(&cell.id, 1);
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
        // Clear worker-dependent explorations/previews/pending reviews while keeping
        // session-level `self.review_outcomes` intact for mutation idempotency & GetReview!
        self.guided = AgentState::default();
        let old_generation = self.worker_generation;
        self.worker_generation += 1;
        self.kernel_generation += 1;
        // Drop and reap old worker BEFORE reconciling expired checkpoint files so late writes
        // from the old worker cannot survive cleanup; if its forwarding thread is still active,
        // wait for `WorkerForwarderClosed` so queued late capture receipts are never dropped!
        let had_worker = self.worker.take().is_some();
        self.fail_pending_worker_rpcs();
        if had_worker && self.active_worker_forwarders.contains(&old_generation) {
            self.retiring_workers.insert(
                old_generation,
                RetiringWorkerState {
                    process_exited: true,
                    forwarder_closed: false,
                },
            );
        } else {
            self.reconcile_expired_checkpoints(Some(old_generation));
        }
        self.kernel_pid = None;
        self.kernel_rss_bytes = None;
        self.stdin_prompt = None;
        self.widget_update_sequences.clear();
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
        self.finish_backend_switch_with_deadline(next_backend, next_worker, actor, None)
    }

    fn finish_backend_switch_with_deadline(
        &mut self,
        next_backend: crate::colab::KernelBackend,
        next_worker: Option<(Worker, Option<Receiver<WorkerEvent>>)>,
        actor: &str,
        op_deadline: Option<Instant>,
    ) -> Reply {
        self.branch.last = None;
        // Keep session-level `self.review_outcomes` across backend switches!
        self.guided = AgentState::default();
        let old_generation = self.worker_generation;
        self.worker_generation += 1;
        self.kernel_generation += 1;
        let old_worker = self.worker.take();
        self.fail_pending_worker_rpcs();
        self.kernel_pid = None;
        self.kernel_rss_bytes = None;
        self.stdin_prompt = None;
        self.widget_update_sequences.clear();
        self.pending_colab_restart = false;
        self.backend = next_backend;
        if let Some((worker, rx)) = next_worker {
            self.install_worker_with_deadline(worker, op_deadline);
            if let Some(rx) = rx {
                self.spawn_worker_forwarder(self.worker_generation, rx);
            }
        }
        // Perform old worker shutdown separately from the switch deadline so switching away from
        // a slow Colab kernel never stalls the committed switch response; reconcile old-generation
        // expired checkpoint files ONLY once BOTH process exit AND forwarder drain have completed!
        if let Some(old_worker) = old_worker {
            let forwarder_closed = !self.active_worker_forwarders.contains(&old_generation);
            self.retiring_workers.insert(
                old_generation,
                RetiringWorkerState {
                    process_exited: false,
                    forwarder_closed,
                },
            );
            let commands = self.commands.clone();
            self.spawn_tracked_background_task(move || {
                drop(old_worker);
                let _ = commands.send(Message::Async(Box::new(AsyncResult::OldWorkerExited {
                    generation: old_generation,
                })));
            });
        } else {
            self.reconcile_expired_checkpoints(Some(old_generation));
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
                let runtime_name = crate::colab::validate_runtime_name(&runtime_name)
                    .map_err(|error| Fault::invalid(format!("{error:#}")))?;
                if self.pending_release_runtimes.contains(&runtime_name) {
                    return Err(Fault::conflict(format!(
                        "Colab runtime {runtime_name} is currently being released in the background; wait for cleanup to finish before reattaching."
                    )));
                }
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
            let (worker, rx) = self.launch_worker(&next_backend, false).map_err(|error| {
                if let Some(mut allocation) = allocation {
                    let py_hint = (!self.config.python.as_os_str().is_empty())
                        .then_some(self.config.python.as_path());
                    allocation.startup_failed(py_hint, error)
                } else {
                    error
                }
            })?;
            Some((worker, Some(rx)))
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

    fn ensure_drive_pull_safe(
        &self,
        path: &Path,
        discard_local: bool,
        actor: &str,
    ) -> Result<(), Fault> {
        if self.active.is_some() || !self.pending.is_empty() || self.pause.is_some() {
            return Err(Fault::conflict(
                "wait for active or queued runs to finish before pulling from Google Drive",
            ));
        }
        if !self.recovered_drafts.is_empty() {
            return Err(Fault::conflict(
                "resolve recovered drafts before pulling from Google Drive",
            ));
        }
        if !discard_local {
            if self.revision != self.saved {
                return Err(Fault::conflict(
                    "save or discard unsaved notebook edits before pulling from Google Drive",
                ));
            }
            if !self.drafts.is_empty() {
                return Err(Fault::conflict(
                    "discard or commit active editor drafts before pulling from Google Drive",
                ));
            }
        } else if self.drafts.keys().any(|owner| owner != actor) {
            return Err(Fault::conflict(
                "another editor has active drafts; save or discard them before pulling from Google Drive",
            ));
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

    fn verify_drive_pull_expectations(
        &self,
        expected_revision: Option<u64>,
        expected_draft_generation: Option<u64>,
    ) -> Result<(), Fault> {
        if let Some(expected_rev) = expected_revision
            && self.revision != expected_rev
        {
            return Err(Fault::changed(
                ErrorCause::NotebookChanged,
                format!(
                    "notebook changed (revision is {}, expected {expected_rev}) before pulling from Google Drive; confirm again before replacing local changes",
                    self.revision
                ),
            ));
        }
        if let Some(expected_gen) = expected_draft_generation
            && self.draft_generation != expected_gen
        {
            return Err(Fault::conflict(
                "drafts changed before pulling from Google Drive; pull cancelled without overwriting new editor drafts",
            ));
        }
        Ok(())
    }

    /// Compute final monotonic cell source revisions for an incoming Drive pull BEFORE writing
    /// anything to disk:
    /// - Uses `highest_cell_revisions` (which retains deleted cell IDs) to defeat ABA reuse on
    ///   remove+restore.
    /// - Uses `checked_add(1)` so `u64::MAX` is rejected cleanly before replacing the notebook.
    /// - Bumps `source_revision` ONLY when source, cell kind, or SQL metadata changed (or the
    ///   cell was previously deleted and restored) — NEVER when only outputs changed (avoiding
    ///   false "Earlier code" badges).
    fn compute_drive_pull_revisions(
        &self,
        incoming: &Notebook,
    ) -> Result<HashMap<String, u64>, Fault> {
        let old_cells: HashMap<&str, (&StoredCell, u64)> = self
            .notebook
            .cells
            .iter()
            .map(|cell| {
                let rev = self
                    .revisions
                    .get(&cell.id)
                    .copied()
                    .unwrap_or_else(|| cell.source_revision());
                (cell.id.as_str(), (cell, rev))
            })
            .collect();
        let mut bumped_revisions: HashMap<String, u64> = HashMap::new();
        for cell in &incoming.cells {
            let incoming_rev = cell.source_revision();
            let highest_seen = self.highest_cell_revisions.get(&cell.id).copied();
            if let Some(&(old_cell, old_rev)) = old_cells.get(cell.id.as_str()) {
                let floor = highest_seen
                    .unwrap_or(0)
                    .max(old_rev)
                    .max(old_cell.result_revision().unwrap_or(0));
                let source_or_meta_changed = cell.source != old_cell.source
                    || cell.kind != old_cell.kind
                    || cell.sql_connection() != old_cell.sql_connection()
                    || cell.sql_into() != old_cell.sql_into();
                if source_or_meta_changed {
                    let incoming_stale = cell
                        .result_revision()
                        .filter(|&r| r != incoming_rev)
                        .unwrap_or(0);
                    let bump_floor = floor.max(incoming_stale);
                    if incoming_rev <= bump_floor {
                        let bumped = bump_floor.checked_add(1).ok_or_else(|| {
                            Fault::conflict(format!(
                                "cell '{}' source revision reached u64::MAX and cannot be bumped during Google Drive pull",
                                cell.id
                            ))
                        })?;
                        bumped_revisions.insert(cell.id.clone(), bumped);
                    }
                } else if incoming_rev < floor {
                    // Code and SQL metadata did not change (e.g. output-only pull where remote
                    // dropped `source_revision`): preserve the local revision without bumping!
                    bumped_revisions.insert(cell.id.clone(), floor);
                }
            } else if let Some(prev_highest) = highest_seen {
                // Cell ID previously existed in this session and was deleted (ABA remove+restore):
                // strictly advance beyond its highest historical revision!
                let incoming_stale = cell
                    .result_revision()
                    .filter(|&r| r != incoming_rev)
                    .unwrap_or(0);
                let bump_floor = prev_highest.max(incoming_stale);
                if incoming_rev <= bump_floor {
                    let bumped = bump_floor.checked_add(1).ok_or_else(|| {
                        Fault::conflict(format!(
                            "cell '{}' source revision reached u64::MAX and cannot be bumped during Google Drive pull",
                            cell.id
                        ))
                    })?;
                    bumped_revisions.insert(cell.id.clone(), bumped);
                }
            }
        }
        Ok(bumped_revisions)
    }

    fn finish_committed_drive_pull(
        &mut self,
        committed: crate::drive::CommittedDrivePull,
        actor: &str,
    ) -> Response {
        let post_commit_error = match (committed.durability_error, committed.manifest_error) {
            (Some(err), _) if committed.outcome.conflict => Some(err.context(
                "notebook was replaced by Google Drive pull before directory durability sync failed, and an external concurrent write modified the file",
            )),
            (Some(err), _) => Some(err.context(
                "notebook was replaced and reloaded from Google Drive, but directory durability sync failed",
            )),
            (None, Some(err)) => Some(err.context(
                "notebook was replaced and reloaded from Google Drive, but saving the local Drive sync manifest failed",
            )),
            (None, None) => None,
        };
        self.reload_after_drive_pull(
            committed.notebook,
            committed.written_sha256,
            committed.outcome,
            post_commit_error.as_ref().map(|err| format!("{err:#}")),
            actor,
        )
    }

    fn reload_after_drive_pull(
        &mut self,
        mut notebook: Notebook,
        hash: String,
        mut outcome: crate::drive::DriveSyncOutcome,
        sync_failure: Option<String>,
        actor: &str,
    ) -> Response {
        // Apply session revision monotonicity (`compute_drive_pull_revisions` +
        // `highest_cell_revisions` + fresh `result_revision` translation) to the notebook being
        // installed — critical when an external concurrent write substituted a different on-disk
        // notebook whose cell IDs collide with prior revisions (ABA protection)!
        let adjusted_revisions = match self.compute_drive_pull_revisions(&notebook) {
            Ok(revisions) => revisions,
            Err(rev_err) => {
                // Disk replacement already committed (e.g. external concurrent write collided with a
                // `u64::MAX` cell revision). Never fail as an ordinary pre-commit conflict: record
                // the actual disk hash, preserve conflict & local drafts, lock the session until
                // reopened, and return `DriveSyncCommittedWithError` so callers know disk changed!
                let detail = match sync_failure {
                    Some(failure) => format!(
                        "{failure}; {}: reopen the notebook before making further edits, runs, or saves",
                        rev_err.message
                    ),
                    None => format!(
                        "notebook was replaced on disk during Google Drive pull, but {}: reopen the notebook before making further edits, runs, or saves",
                        rev_err.message
                    ),
                };
                self.file_hash = Some(hash);
                outcome.conflict = true;
                outcome.drive.state = crate::drive::DriveSyncState::Conflict;
                outcome.drive.message = Some(detail.clone());
                self.drive = Some(outcome.drive.clone());
                self.reopen_required = Some(detail.clone());
                self.emit(
                    "drive_sync_failed",
                    None,
                    Some(actor),
                    Some(error_output(&detail)),
                );
                self.replay.invalidate();
                return Ok(Reply::DriveSyncCommittedWithError {
                    outcome,
                    message: detail,
                });
            }
        };
        let revisions_adjusted = !adjusted_revisions.is_empty();
        if revisions_adjusted {
            for cell in &mut notebook.cells {
                if let Some(&final_rev) = adjusted_revisions.get(&cell.id) {
                    let incoming_source_rev = cell.source_revision();
                    let translated_result_rev = cell
                        .result_revision()
                        .filter(|&res_rev| res_rev == incoming_source_rev)
                        .map(|_| final_rev);
                    cell.set_source_revision(final_rev);
                    if let Some(res_rev) = translated_result_rev {
                        cell.set_result_revision(res_rev);
                    }
                }
            }
        }
        self.revisions = notebook
            .cells
            .iter()
            .map(|cell| (cell.id.clone(), cell.source_revision()))
            .collect();
        self.record_all_current_revisions();
        self.notebook = notebook;
        self.file_hash = Some(hash);
        self.revision += 1;
        if !revisions_adjusted {
            self.saved = self.revision;
        }
        self.results.clear();
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.kept.clear();
        if self.drafts.remove(actor).is_some() {
            self.draft_generation += 1;
        }
        self.loaded_output_generation = self.sequence + 1;
        self.cell_output_generations.clear();
        if let Err(error) = self.checkpoint() {
            self.checkpoint_required = true;
            self.emit(
                "recovery_error",
                None,
                None,
                Some(error_output(&format!("{error:#}"))),
            );
        }
        self.drive = Some(outcome.drive.clone());
        if let Some(failure) = sync_failure {
            self.emit(
                "drive_sync_failed",
                None,
                Some(actor),
                Some(error_output(&failure)),
            );
            self.replay.invalidate();
            return Ok(Reply::DriveSyncCommittedWithError {
                outcome,
                message: failure,
            });
        }
        self.emit("drive_synced", None, Some(actor), None);
        self.replay.invalidate();
        Ok(Reply::DriveSynced(outcome))
    }

    fn refresh_drive_link_after_failure(
        &mut self,
        path: &Path,
        actor: &str,
        message: &str,
        always_emit: bool,
    ) {
        let mut link_changed = false;
        if self.config.path.as_deref() == Some(path) {
            let refreshed = crate::drive::status_for_path(path, self.revision != self.saved);
            let changed = match (&self.drive, &refreshed) {
                (Some(prev), Some(curr)) => prev.file_id != curr.file_id,
                (None, Some(_)) | (Some(_), None) => true,
                (None, None) => false,
            };
            if changed {
                self.drive = refreshed;
                link_changed = true;
            }
        }
        if always_emit || link_changed {
            // Advance stream sequence FIRST with updated `SessionState` (`drive` +
            // `drive_sync_in_flight: false`) and THEN invalidate replay when the link changed so
            // subscribers already caught up at the prior sequence receive a fresh `Projection`!
            self.emit(
                "drive_sync_failed",
                None,
                Some(actor),
                Some(error_output(message)),
            );
            if link_changed {
                self.replay.invalidate();
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn drive_sync(
        &mut self,
        force: bool,
        pull: bool,
        discard_local: bool,
        expected_revision: Option<u64>,
        expected_draft_generation: Option<u64>,
        expected_file_id: Option<String>,
        operation_id: Option<String>,
        actor: &str,
    ) -> Response {
        let op_id = operation_id.filter(|id| !id.is_empty());
        let path = match self.config.path.clone() {
            Some(path) => path,
            None => {
                if pull && let Some(id) = op_id {
                    self.last_drive_pull_outcome = Some(DrivePullCompletion {
                        operation_id: id,
                        committed: false,
                    });
                }
                return Err(Fault::conflict(
                    "save the notebook before syncing with Google Drive",
                ));
            }
        };
        let py_hint =
            (!self.config.python.as_os_str().is_empty()).then_some(self.config.python.clone());
        if pull {
            let result = (|| -> Response {
                self.verify_drive_pull_expectations(expected_revision, expected_draft_generation)?;
                if let Some(expected_id) = expected_file_id.as_deref() {
                    crate::drive::verify_expected_file_id(&path, expected_id)?;
                }
                self.ensure_drive_pull_safe(&path, discard_local, actor)?;
                let staged = crate::drive::stage_drive_pull_with_expected_file_id(
                    py_hint.as_deref(),
                    &path,
                    discard_local,
                    expected_file_id.as_deref(),
                )?;
                self.verify_drive_pull_expectations(expected_revision, expected_draft_generation)?;
                let bumped_revisions =
                    self.compute_drive_pull_revisions(staged.parsed_notebook())?;
                let committed = crate::drive::commit_drive_pull_checked_with_revisions(
                    staged,
                    discard_local,
                    &bumped_revisions,
                    self.file_hash.as_deref(),
                )?;
                if let Some(id) = op_id.clone() {
                    self.last_drive_pull_outcome = Some(DrivePullCompletion {
                        operation_id: id,
                        committed: true,
                    });
                }
                self.finish_committed_drive_pull(committed, actor)
            })();
            if let Err(ref fault) = result {
                if let Some(id) = op_id {
                    self.last_drive_pull_outcome = Some(DrivePullCompletion {
                        operation_id: id,
                        committed: false,
                    });
                }
                self.refresh_drive_link_after_failure(&path, actor, &fault.message, false);
            }
            return result;
        }
        if let Some(expected_id) = expected_file_id.as_deref()
            && let Err(error) = crate::drive::verify_expected_file_id(&path, expected_id)
        {
            let fault = Fault::from(error);
            self.refresh_drive_link_after_failure(&path, actor, &fault.message, false);
            return Err(fault);
        }
        if self.revision != self.saved {
            self.save(self.revision, None, false, false, actor)?;
        }
        let staged = match crate::drive::stage_drive_push_with_expected_file_id(
            &path,
            expected_file_id.as_deref(),
        ) {
            Ok(staged) => staged,
            Err(error) => {
                let fault = Fault::from(error);
                self.refresh_drive_link_after_failure(&path, actor, &fault.message, false);
                return Err(fault);
            }
        };
        let outcome = match crate::drive::execute_drive_push(py_hint.as_deref(), staged, force) {
            Ok(outcome) => outcome,
            Err(error) => {
                let fault = Fault::from(error);
                self.refresh_drive_link_after_failure(&path, actor, &fault.message, false);
                return Err(fault);
            }
        };
        let refreshed = crate::drive::status_for_path(&path, self.revision != self.saved)
            .unwrap_or_else(|| outcome.drive.clone());
        self.drive = Some(refreshed.clone());
        self.emit("drive_synced", None, Some(actor), None);
        self.replay.invalidate();
        Ok(Reply::DriveSynced(crate::drive::DriveSyncOutcome {
            drive: refreshed,
            ..outcome
        }))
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
        expected_cells: Option<Vec<(String, u64)>>,
        actor: &str,
    ) -> Response {
        if request_id.is_empty() || request_id.len() > 256 {
            return Err(Fault::invalid("request ID must contain 1 to 256 bytes"));
        }
        let original = Request::RunRange {
            scope,
            cell: cell.clone(),
            request_id: request_id.clone(),
            expected_cells: expected_cells.clone(),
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
        if let Some(expected) = expected_cells.as_ref() {
            let actual: Vec<(String, u64)> = self.notebook.cells[range.clone()]
                .iter()
                .map(|c| (c.id.clone(), self.revisions[&c.id]))
                .collect();
            if actual != *expected {
                return Err(Fault::changed(
                    ErrorCause::NotebookChanged,
                    "The cells in this run range changed before execution; review the cells and try again.",
                ));
            }
        }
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
            kernel_generation: self.kernel_generation,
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
        self.record_highest_revision(&view.id, 1);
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
        let next_revision = self.bump_revision_value(&cell, revision)?;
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
        self.record_highest_revision(&cell, next_revision);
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
        let next_rev = self.bump_revision_value(&id, current_rev)?;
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
        self.record_all_current_revisions();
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
        let next_rev = self.bump_revision_value(&id, current_rev)?;
        let next = self.notebook.cells.remove(index + 1);
        let next_id = next.id.clone();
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
        self.record_all_current_revisions();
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
        expected_revision: Option<u64>,
        actor: &str,
    ) -> Response {
        let index = self
            .notebook
            .cells
            .iter()
            .position(|cell| cell.id == id)
            .ok_or_else(|| Fault::missing("cell not found"))?;
        let old_revision = self.revisions[&id];
        if let Some(expected) = expected_revision
            && old_revision != expected
        {
            return Err(Fault::changed(
                ErrorCause::CellChanged,
                format!("cell revision is {old_revision}, expected {expected}"),
            ));
        }
        if self.notebook.cells[index].kind != CellKind::Sql {
            return Err(Fault::invalid("SQL metadata requires a SQL cell"));
        }
        let mut candidate = self.notebook.cells[index].clone();
        candidate.set_sql_connection(connection);
        candidate.set_sql_into(into);
        if candidate.meta == self.notebook.cells[index].meta {
            return Ok(Reply::Cell(self.cell_view(&self.notebook.cells[index])));
        }
        // Validate revision bump BEFORE mutating cell metadata so u64::MAX overflow leaves
        // `sql_connection` and `sql_into` completely untouched!
        let next_revision = self.bump_revision_value(&id, old_revision)?;
        let old_meta = std::mem::replace(&mut self.notebook.cells[index].meta, candidate.meta);
        self.notebook.cells[index].set_source_revision(next_revision);
        self.revisions.insert(id.clone(), next_revision);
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
        self.record_highest_revision(&id, next_revision);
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

    fn stdin_reply(
        &mut self,
        run: String,
        text: String,
        sequence: Option<u64>,
        actor: &str,
    ) -> Response {
        let Some(current) = self.stdin_prompt.as_ref() else {
            return Err(Fault::conflict("no pending stdin prompt for run"));
        };
        if self.active.as_deref() != Some(run.as_str()) || current.run != run {
            return Err(Fault::conflict("no pending stdin prompt for run"));
        }
        match sequence {
            Some(expected_seq) if expected_seq != current.sequence => {
                return Err(Fault::conflict("stdin prompt has changed"));
            }
            None if current.sequence > 1 => {
                return Err(Fault::conflict(
                    "stdin prompt sequence is required after the first prompt; prompt has changed",
                ));
            }
            _ => {}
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

    fn widget_update(
        &mut self,
        widget_id: String,
        value: Value,
        client_id: Option<String>,
        sequence: Option<u64>,
        kernel_generation: Option<u64>,
        actor: &str,
    ) -> Response {
        if widget_id.is_empty() {
            return Err(Fault::invalid("widget_id cannot be empty"));
        }
        if let Some(expected_generation) = kernel_generation
            && expected_generation != self.kernel_generation
        {
            // Delayed widget update targeting a previous kernel epoch: silently ignore without
            // forwarding to Python, advancing sequences, or bumping vars_generation.
            return Ok(Reply::Ok);
        }
        if let (Some(client_id), Some(seq)) = (client_id, sequence) {
            if client_id.is_empty() || client_id.len() > 256 {
                return Err(Fault::invalid(
                    "widget update client_id must contain 1 to 256 bytes",
                ));
            }
            let key = (client_id, widget_id.clone());
            if let Some(&last_seq) = self.widget_update_sequences.get(&key)
                && seq <= last_seq
            {
                return Ok(Reply::Ok);
            }
            let Some(worker) = self.worker.as_ref() else {
                return Err(Fault {
                    cause: Some(ErrorCause::Disconnected),
                    code: "unavailable",
                    message:
                        "Python interpreter is unavailable; retry widget update after runtime reconnects"
                            .into(),
                });
            };
            if !worker.info().extended {
                return Err(Fault {
                    cause: Some(ErrorCause::Disconnected),
                    code: "unavailable",
                    message: "Python worker runtime does not support widget updates".into(),
                });
            }
            worker
                .widget_update(&widget_id, &value)
                .map_err(|err| Fault {
                    cause: Some(ErrorCause::Disconnected),
                    code: "unavailable",
                    message: format!("failed to deliver widget update to Python worker: {err:#}"),
                })?;
            self.widget_update_sequences.insert(key, seq);
        } else if let Some(worker) = self.worker.as_ref()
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
        let mut snapshot = self.state().into_snapshot(
            &self.cursor(),
            self.notebook
                .cells
                .iter()
                .map(|cell| self.cell_view(cell))
                .collect(),
        );
        snapshot.draft_generation = self.draft_generation;
        snapshot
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
                self.run_kernel_generations
                    .insert(id.clone(), self.kernel_generation);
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
        self.ensure_worker_with_deadline(None)
    }

    fn ensure_worker_with_deadline(&mut self, deadline: Option<Instant>) -> Result<()> {
        if self.worker.is_none() {
            ensure!(
                !self.worker_init_in_flight(),
                "wait for the in-flight runtime reconnection or backend switch to finish"
            );
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(std::io::Error::new(
                    ErrorKind::TimedOut,
                    "runtime startup timed out before launching worker",
                )
                .into());
            }
            let launched = self
                .launch_worker_with_deadline(
                    &self.backend.clone(),
                    self.pending_colab_restart,
                    deadline,
                )
                .and_then(|(worker, rx)| {
                    self.branch.restore_with_deadline(&worker, deadline)?;
                    Ok((worker, rx))
                });
            if let Err(status_err) = self
                .branch
                .restore_status_with_deadline(launched.is_ok(), deadline)
            {
                self.branch.report(status_err);
            }
            let (worker, rx) = launched?;
            self.branch.last = None;
            self.worker_generation += 1;
            self.pending_colab_restart = false;
            self.install_worker_with_deadline(worker, deadline);
            self.spawn_worker_forwarder(self.worker_generation, rx);
        }
        Ok(())
    }

    fn ensure_python_verified_with_deadline(&mut self, deadline: Option<Instant>) -> Result<()> {
        if !self.python_verified {
            let (version, resolved) = match deadline {
                Some(deadline) => client::resolve_python_with_version_deadline(
                    self.config.explicit_python.as_deref(),
                    &self.config.cwd,
                    deadline,
                )?,
                None => client::resolve_python_with_version(
                    self.config.explicit_python.as_deref(),
                    &self.config.cwd,
                )?,
            };
            self.config.python = resolved;
            self.python_version = Some(version);
            self.python_verified = true;
            let _ = self.persist_config();
        }
        Ok(())
    }

    fn spawn_worker_forwarder(&mut self, generation: u64, rx: Receiver<WorkerEvent>) {
        self.active_worker_forwarders.insert(generation);
        let commands = self.commands.clone();
        let handle = thread::spawn(move || {
            for event in rx {
                if commands.send(Message::Worker(generation, event)).is_err() {
                    return;
                }
            }
            let _ = commands.send(Message::Async(Box::new(
                AsyncResult::WorkerForwarderClosed { generation },
            )));
        });
        if let Some(prev) = self.worker_forwarder_handles.insert(generation, handle) {
            self.background_release_tasks
                .retain(|task| !task.is_finished());
            self.background_release_tasks.push(prev);
        }
    }

    fn launch_worker(
        &mut self,
        backend: &crate::colab::KernelBackend,
        restart: bool,
    ) -> Result<(Worker, Receiver<WorkerEvent>)> {
        self.launch_worker_with_deadline(backend, restart, None)
    }

    fn launch_worker_with_deadline(
        &mut self,
        backend: &crate::colab::KernelBackend,
        restart: bool,
        deadline: Option<Instant>,
    ) -> Result<(Worker, Receiver<WorkerEvent>)> {
        self.ensure_python_verified_with_deadline(deadline)?;
        let (tx, rx) = mpsc::channel();
        let worker = match deadline {
            Some(deadline) => Worker::launch_with_deadline(
                &self.config.python,
                &self.config.cwd,
                backend,
                restart,
                self.branch.child(),
                deadline,
                tx,
            )?,
            None => Worker::launch(
                &self.config.python,
                &self.config.cwd,
                backend,
                restart,
                self.branch.child(),
                tx,
            )?,
        };
        Ok((worker, rx))
    }

    fn remote_capture_cleanup_key(
        checkpoint_id: &str,
        runtime_name: &str,
        manifest_sha256: &str,
    ) -> (String, String, String) {
        (
            checkpoint_id.to_owned(),
            crate::colab::normalize_runtime_name(runtime_name),
            manifest_sha256.to_owned(),
        )
    }

    pub(in crate::session) fn is_remote_capture_cleanup_completed(
        &self,
        checkpoint_id: &str,
        runtime_name: &str,
        manifest_sha256: &str,
    ) -> bool {
        let key = Self::remote_capture_cleanup_key(checkpoint_id, runtime_name, manifest_sha256);
        self.completed_remote_capture_cleanups.contains(&key)
    }

    pub(in crate::session) fn record_unresolved_remote_capture_cleanup(
        &mut self,
        entry: UnresolvedRemoteCaptureCleanup,
    ) {
        self.record_unresolved_remote_capture_cleanup_with_deadline(entry, None);
    }

    pub(in crate::session) fn record_unresolved_remote_capture_cleanup_with_deadline(
        &mut self,
        mut entry: UnresolvedRemoteCaptureCleanup,
        deadline: Option<Instant>,
    ) {
        entry.runtime_name = crate::colab::normalize_runtime_name(&entry.runtime_name);
        if self.is_remote_capture_cleanup_completed(
            &entry.checkpoint_id,
            &entry.runtime_name,
            &entry.manifest_sha256,
        ) {
            return;
        }
        let cp_id = entry.checkpoint_id.clone();
        self.unresolved_remote_capture_cleanups
            .insert(cp_id.clone(), entry.clone());
        match self
            .branch
            .upsert_remote_capture_cleanups_with_deadline(&[entry], deadline)
        {
            Ok(()) => {
                // Already durably persisted to shared disk: treat as shared-synced so shutdown
                // will not overwrite another session's later completion, and future retries will
                // reconcile against the shared file first.
                self.dirty_remote_capture_cleanups.remove(&cp_id);
                self.loaded_remote_capture_cleanups.insert(cp_id);
            }
            Err(error) => {
                // Local write failed or timed out: mark dirty so shutdown retries persisting it.
                self.dirty_remote_capture_cleanups.insert(cp_id.clone());
                self.loaded_remote_capture_cleanups.remove(&cp_id);
                self.branch.report(format!(
                    "Could not persist unresolved remote capture cleanup record: {error:#}"
                ));
            }
        }
    }

    fn retain_unresolved_remote_capture_cleanup(
        &mut self,
        mut entry: UnresolvedRemoteCaptureCleanup,
    ) {
        entry.runtime_name = crate::colab::normalize_runtime_name(&entry.runtime_name);
        if self.is_remote_capture_cleanup_completed(
            &entry.checkpoint_id,
            &entry.runtime_name,
            &entry.manifest_sha256,
        ) {
            return;
        }
        // If this entry was loaded from (or already persisted to) shared disk and is not dirty,
        // keep it in memory without re-writing to disk so we never resurrect a record another
        // session already completed and removed!
        if self
            .loaded_remote_capture_cleanups
            .contains(&entry.checkpoint_id)
            && !self
                .dirty_remote_capture_cleanups
                .contains(&entry.checkpoint_id)
        {
            self.unresolved_remote_capture_cleanups
                .insert(entry.checkpoint_id.clone(), entry);
            return;
        }
        self.record_unresolved_remote_capture_cleanup(entry);
    }

    pub(in crate::session) fn complete_remote_capture_cleanup(
        &mut self,
        checkpoint_id: &str,
        runtime_name: &str,
        manifest_sha256: &str,
    ) {
        let key = Self::remote_capture_cleanup_key(checkpoint_id, runtime_name, manifest_sha256);
        let target_rt = key.1.clone();
        self.completed_remote_capture_cleanups.insert(key);
        self.in_flight_remote_capture_cleanups.retain(|_, other| {
            !(other.checkpoint_id == checkpoint_id
                && other.runtime_name == target_rt
                && other.manifest_sha256 == manifest_sha256)
        });
        self.expired_remote_capture_cleanups.retain(|_, other| {
            !(other.checkpoint_id == checkpoint_id
                && other.runtime_name == target_rt
                && other.manifest_sha256 == manifest_sha256)
        });
        let should_remove = self
            .unresolved_remote_capture_cleanups
            .get(checkpoint_id)
            .is_some_and(|stored| {
                stored.runtime_name == target_rt && stored.manifest_sha256 == manifest_sha256
            });
        if should_remove {
            self.unresolved_remote_capture_cleanups
                .remove(checkpoint_id);
            self.dirty_remote_capture_cleanups.remove(checkpoint_id);
            self.loaded_remote_capture_cleanups.remove(checkpoint_id);
        }
        if let Err(error) =
            self.branch
                .remove_remote_capture_cleanup(checkpoint_id, &target_rt, manifest_sha256)
        {
            self.branch.report(format!(
                "Could not clear persisted remote capture cleanup record for {checkpoint_id}: {error:#}"
            ));
        }
    }

    fn persist_unresolved_remote_capture_cleanups(&mut self) {
        // Persist ONLY locally created records whose earlier disk write failed (dirty). Never
        // re-persist untouched records loaded from shared disk, which another session (e.g.
        // parent/child branch) may already have completed and removed!
        if self.dirty_remote_capture_cleanups.is_empty() {
            return;
        }
        let entries: Vec<UnresolvedRemoteCaptureCleanup> = self
            .dirty_remote_capture_cleanups
            .iter()
            .filter_map(|cp_id| self.unresolved_remote_capture_cleanups.get(cp_id))
            .filter(|entry| {
                !self.is_remote_capture_cleanup_completed(
                    &entry.checkpoint_id,
                    &entry.runtime_name,
                    &entry.manifest_sha256,
                )
            })
            .cloned()
            .collect();
        if entries.is_empty() {
            self.dirty_remote_capture_cleanups.clear();
            return;
        }
        match self.branch.upsert_remote_capture_cleanups(&entries) {
            Ok(()) => {
                for entry in entries {
                    self.dirty_remote_capture_cleanups
                        .remove(&entry.checkpoint_id);
                    self.loaded_remote_capture_cleanups
                        .insert(entry.checkpoint_id);
                }
            }
            Err(error) => {
                self.branch.report(format!(
                    "Could not persist unresolved remote capture cleanups on shutdown: {error:#}"
                ));
            }
        }
    }

    #[cfg(test)]
    fn reconcile_loaded_remote_capture_cleanups(&mut self) {
        let _ = self.reconcile_loaded_remote_capture_cleanups_with_deadline(None);
    }

    fn reconcile_loaded_remote_capture_cleanups_with_deadline(
        &mut self,
        op_deadline: Option<Instant>,
    ) -> bool {
        if self.loaded_remote_capture_cleanups.is_empty() {
            return true;
        }
        if op_deadline.is_some_and(|d| Instant::now() >= d) {
            return false;
        }
        let Ok(on_disk) = self
            .branch
            .load_remote_capture_cleanups_with_deadline(op_deadline)
        else {
            return false;
        };
        let disk_keys: HashSet<(String, String, String)> = on_disk
            .into_iter()
            .map(|entry| {
                Self::remote_capture_cleanup_key(
                    &entry.checkpoint_id,
                    &entry.runtime_name,
                    &entry.manifest_sha256,
                )
            })
            .collect();
        let stale: Vec<UnresolvedRemoteCaptureCleanup> = self
            .loaded_remote_capture_cleanups
            .iter()
            .filter(|cp_id| !self.dirty_remote_capture_cleanups.contains(*cp_id))
            .filter_map(|cp_id| {
                let entry = self.unresolved_remote_capture_cleanups.get(cp_id)?;
                let key = Self::remote_capture_cleanup_key(
                    &entry.checkpoint_id,
                    &entry.runtime_name,
                    &entry.manifest_sha256,
                );
                (!disk_keys.contains(&key)).then(|| entry.clone())
            })
            .collect();
        for entry in stale {
            let key = Self::remote_capture_cleanup_key(
                &entry.checkpoint_id,
                &entry.runtime_name,
                &entry.manifest_sha256,
            );
            let target_rt = key.1.clone();
            // Another session already completed and removed this shared cleanup record: mark its
            // exact `(checkpoint_id, runtime_name, manifest_sha256)` complete locally and drop
            // matching active/expired requests so a later failure/timeout never re-writes it!
            self.completed_remote_capture_cleanups.insert(key);
            self.in_flight_remote_capture_cleanups.retain(|_, other| {
                !(other.checkpoint_id == entry.checkpoint_id
                    && other.runtime_name == target_rt
                    && other.manifest_sha256 == entry.manifest_sha256)
            });
            self.expired_remote_capture_cleanups.retain(|_, other| {
                !(other.checkpoint_id == entry.checkpoint_id
                    && other.runtime_name == target_rt
                    && other.manifest_sha256 == entry.manifest_sha256)
            });
            self.unresolved_remote_capture_cleanups
                .remove(&entry.checkpoint_id);
            self.loaded_remote_capture_cleanups
                .remove(&entry.checkpoint_id);
        }
        true
    }

    #[cfg(test)]
    pub(in crate::session) fn dispatch_remote_capture_cleanup(
        &mut self,
        checkpoint_id: &str,
        runtime_name: &str,
        manifest_sha256: &str,
    ) -> bool {
        self.dispatch_remote_capture_cleanup_with_deadline(
            checkpoint_id,
            runtime_name,
            manifest_sha256,
            None,
        )
    }

    pub(in crate::session) fn dispatch_remote_capture_cleanup_with_deadline(
        &mut self,
        checkpoint_id: &str,
        runtime_name: &str,
        manifest_sha256: &str,
        op_deadline: Option<Instant>,
    ) -> bool {
        let target_rt = crate::colab::normalize_runtime_name(runtime_name);
        if self.is_remote_capture_cleanup_completed(checkpoint_id, &target_rt, manifest_sha256) {
            return true;
        }
        if self.loaded_remote_capture_cleanups.contains(checkpoint_id) {
            if !self.reconcile_loaded_remote_capture_cleanups_with_deadline(op_deadline) {
                // Could not acquire `remote_capture_cleanups.lock` before `op_deadline`: retain
                // for later retry without blocking past `op_deadline`!
                return false;
            }
            if !self
                .unresolved_remote_capture_cleanups
                .contains_key(checkpoint_id)
            {
                return true;
            }
        }
        if op_deadline.is_some_and(|d| Instant::now() >= d) {
            return false;
        }
        let active_rt = self
            .backend
            .runtime_name()
            .map(crate::colab::normalize_runtime_name);
        if active_rt.as_deref() != Some(target_rt.as_str()) {
            return false;
        }
        let already_in_flight = self.in_flight_remote_capture_cleanups.values().any(|c| {
            c.worker_generation == self.worker_generation && c.checkpoint_id == checkpoint_id
        });
        if already_in_flight {
            return true;
        }
        let Some(worker) = self.worker.as_ref() else {
            return false;
        };
        let cleanup_req = new_id();
        if worker
            .start_checkpoint(
                &cleanup_req,
                &self.branch.data(),
                checkpoint_id,
                crate::worker::CheckpointCommand::Delete { manifest_sha256 },
            )
            .is_ok()
        {
            self.in_flight_remote_capture_cleanups.insert(
                cleanup_req,
                InFlightRemoteCaptureCleanup {
                    worker_generation: self.worker_generation,
                    checkpoint_id: checkpoint_id.to_owned(),
                    runtime_name: target_rt,
                    manifest_sha256: manifest_sha256.to_owned(),
                    deadline: Instant::now() + CHECKPOINT_TIMEOUT,
                },
            );
            return true;
        }
        false
    }

    fn finish_remote_capture_cleanup(
        &mut self,
        cleanup: InFlightRemoteCaptureCleanup,
        generation: u64,
        result: Value,
        error: Option<String>,
    ) {
        if self.is_remote_capture_cleanup_completed(
            &cleanup.checkpoint_id,
            &cleanup.runtime_name,
            &cleanup.manifest_sha256,
        ) {
            return;
        }
        if cleanup.worker_generation != generation {
            self.retain_unresolved_remote_capture_cleanup(UnresolvedRemoteCaptureCleanup {
                checkpoint_id: cleanup.checkpoint_id,
                runtime_name: cleanup.runtime_name,
                manifest_sha256: cleanup.manifest_sha256,
            });
            return;
        }
        let matched_id = result.get("checkpoint_id").and_then(Value::as_str)
            == Some(cleanup.checkpoint_id.as_str());
        if error.is_none() && matched_id {
            self.complete_remote_capture_cleanup(
                &cleanup.checkpoint_id,
                &cleanup.runtime_name,
                &cleanup.manifest_sha256,
            );
        } else {
            let reason = error
                .unwrap_or_else(|| "incomplete or mismatched checkpoint_id in delete reply".into());
            let checkpoint_id = cleanup.checkpoint_id.clone();
            let runtime_name = cleanup.runtime_name.clone();
            self.retain_unresolved_remote_capture_cleanup(UnresolvedRemoteCaptureCleanup {
                checkpoint_id: cleanup.checkpoint_id,
                runtime_name: cleanup.runtime_name,
                manifest_sha256: cleanup.manifest_sha256,
            });
            self.branch.report(format!(
                "Deferred remote cleanup for timed-out checkpoint {checkpoint_id} on Colab runtime {runtime_name} failed ({reason}); retained for retry."
            ));
        }
    }

    #[cfg(test)]
    fn install_worker(&mut self, worker: Worker) {
        self.install_worker_with_deadline(worker, None);
    }

    pub(in crate::session) fn install_worker_with_deadline(
        &mut self,
        worker: Worker,
        op_deadline: Option<Instant>,
    ) {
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
        // Reconcile previously loaded shared cleanup records against disk BEFORE dispatching
        // retries so records already completed by another session are dropped cleanly. Bound
        // lock acquisition by `op_deadline` so checkpoint reconnect never blocks past its deadline!
        let reconciled = self.reconcile_loaded_remote_capture_cleanups_with_deadline(op_deadline);
        if !reconciled {
            return;
        }
        // Dispatch any deferred remote capture cleanups that belong to THIS exact Colab runtime,
        // retaining each record in `unresolved_remote_capture_cleanups` until a matching
        // successful checkpoint-delete receipt arrives!
        if let Some(active_rt) = self
            .backend
            .runtime_name()
            .map(crate::colab::normalize_runtime_name)
        {
            let matching: Vec<(String, String, String)> = self
                .unresolved_remote_capture_cleanups
                .values()
                .filter(|entry| entry.runtime_name == active_rt)
                .map(|entry| {
                    (
                        entry.checkpoint_id.clone(),
                        entry.runtime_name.clone(),
                        entry.manifest_sha256.clone(),
                    )
                })
                .collect();
            for (cp_id, runtime_name, manifest_sha256) in matching {
                if op_deadline.is_some_and(|d| Instant::now() >= d) {
                    break;
                }
                let _ = self.dispatch_remote_capture_cleanup_with_deadline(
                    &cp_id,
                    &runtime_name,
                    &manifest_sha256,
                    op_deadline,
                );
            }
        }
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
            // Preserve expired checkpoint cleanup responsibilities across worker generation changes:
            // handle late checkpoint replies or disconnect notifications from earlier workers!
            match event {
                WorkerEvent::Checkpoint {
                    request_id,
                    result,
                    error,
                } => {
                    if self
                        .in_flight_remote_capture_cleanups
                        .get(&request_id)
                        .is_some_and(|c| c.worker_generation == generation)
                        && let Some(cleanup) =
                            self.in_flight_remote_capture_cleanups.remove(&request_id)
                    {
                        self.finish_remote_capture_cleanup(cleanup, generation, result, error);
                    } else if self
                        .expired_remote_capture_cleanups
                        .get(&request_id)
                        .is_some_and(|c| c.worker_generation == generation)
                        && let Some(cleanup) =
                            self.expired_remote_capture_cleanups.remove(&request_id)
                    {
                        self.finish_remote_capture_cleanup(cleanup, generation, result, error);
                    } else if self.retiring_workers.contains_key(&generation) {
                        // Keep late capture/download receipts attached to the retiring worker
                        // generation until BOTH confirmed process exit (`OldWorkerExited`) AND
                        // forwarder drain (`WorkerForwarderClosed`) so local files are never
                        // cleaned up while the retiring process is alive and late captures
                        // are never dropped unmatched!
                        if let Some(ExpiredCheckpointOp::Capture {
                            checkpoint_id,
                            worker_generation,
                            late_manifest_sha256,
                            ..
                        }) = self.expired_checkpoints.get_mut(&request_id)
                            && *worker_generation == generation
                            && error.is_none()
                            && result
                                .get("checkpoint_id")
                                .and_then(Value::as_str)
                                .is_none_or(|cid| cid == checkpoint_id)
                            && let Some(manifest) =
                                result.get("manifest_sha256").and_then(Value::as_str)
                        {
                            *late_manifest_sha256 = Some(manifest.to_owned());
                        } else if matches!(
                            self.expired_checkpoints.get(&request_id),
                            Some(ExpiredCheckpointOp::Delete {
                                worker_generation,
                                ..
                            }) if *worker_generation == generation
                        ) && let Some(expired) = self.expired_checkpoints.remove(&request_id)
                        {
                            self.handle_expired_checkpoint_event(expired, result, error);
                        }
                    } else if self
                        .expired_checkpoints
                        .get(&request_id)
                        .is_some_and(|op| op.worker_generation() == generation)
                        && let Some(expired) = self.expired_checkpoints.remove(&request_id)
                    {
                        self.handle_expired_checkpoint_event(expired, result, error);
                    }
                }
                WorkerEvent::Disconnected(_)
                    // Never remove expired-checkpoint cleanup records while a retiring worker
                    // process is still alive (socket shutdown happens before child exit!).
                    if !self.retiring_workers.contains_key(&generation) =>
                {
                    self.reconcile_expired_checkpoints(Some(generation));
                }
                _ => {}
            }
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
                self.stdin_prompt_sequence += 1;
                self.stdin_prompt = Some(StdinPrompt {
                    run: run.clone(),
                    prompt,
                    password,
                    sequence: self.stdin_prompt_sequence,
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
                                let message = if message.trim().is_empty() {
                                    format!("schema introspection failed for '{connection}'")
                                } else {
                                    message
                                };
                                Reply::Error {
                                    code: "invalid".into(),
                                    message,
                                    cause: None,
                                }
                            } else {
                                let cache =
                                    crate::connections::SchemaCache::new(connection, tables);
                                // Preserve the last good cached schema instead of overwriting it
                                // with an empty table list from a truncated or empty response.
                                if !cache.tables.is_empty() {
                                    self.save_schema_cache(&cache);
                                }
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
                    let deadline = Some(pending.deadline);
                    let reply = match pending.kind {
                        WorkerRpcKind::CheckpointCapture(capture) => {
                            self.finish_async_capture(*capture, result, error, deadline)
                        }
                        WorkerRpcKind::CheckpointDownload { checkpoint_id } => {
                            self.finish_async_download(&checkpoint_id, result, error, deadline)
                        }
                        WorkerRpcKind::CheckpointDelete { checkpoint_id } => {
                            self.finish_async_delete(&checkpoint_id, result, error, deadline)
                        }
                        _ => Reply::Error {
                            code: "invalid".into(),
                            message: "unexpected checkpoint event".into(),
                            cause: None,
                        },
                    };
                    self.complete_worker_rpc(pending.recipient, reply);
                } else if let Some(expired) = self.expired_checkpoints.remove(&request_id) {
                    self.handle_expired_checkpoint_event(expired, result, error);
                } else if let Some(cleanup) =
                    self.in_flight_remote_capture_cleanups.remove(&request_id)
                {
                    self.finish_remote_capture_cleanup(cleanup, generation, result, error);
                } else if let Some(cleanup) =
                    self.expired_remote_capture_cleanups.remove(&request_id)
                {
                    self.finish_remote_capture_cleanup(cleanup, generation, result, error);
                }
            }
            WorkerEvent::Disconnected(message) => {
                let lost_experiments = std::mem::take(&mut self.guided.experiments);
                let lost_imports = std::mem::take(&mut self.guided.imports);
                self.branch.last = None;
                // Keep session-level `self.review_outcomes` across worker disconnects!
                self.guided = AgentState::default();
                let exited_generation = self.worker_generation;
                drop(self.worker.take());
                self.kernel_pid = None;
                self.kernel_rss_bytes = None;
                self.stdin_prompt = None;
                self.kernel_generation += 1;
                self.widget_update_sequences.clear();
                self.vars_generation += 1;
                self.fail_pending_worker_rpcs();
                self.reconcile_expired_checkpoints(Some(exited_generation));
                if let Some(id) = self.active.clone() {
                    self.add_output(&id, error_output(&message));
                    self.unknown_runs.push(id.clone());
                    self.finish(&id, Outcome::Unknown, PauseReason::WorkerLost);
                    self.results.clear();
                    self.emit("worker_lost", Some(&id), None, Some(error_output(&message)));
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
                    self.results.clear();
                    self.emit("worker_lost", Some(&id), None, Some(error_output(&message)));
                } else {
                    self.results.clear();
                    self.emit("worker_lost", None, None, Some(error_output(&message)));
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
                self.replay.invalidate();
            }
            _ => {}
        }
    }

    fn handle_expired_checkpoint_event(
        &mut self,
        expired: ExpiredCheckpointOp,
        result: Value,
        error: Option<String>,
    ) {
        match expired {
            ExpiredCheckpointOp::Capture {
                checkpoint_id,
                backend,
                runtime_name,
                late_manifest_sha256,
                ..
            } => {
                let manifest = if error.is_none()
                    && result
                        .get("checkpoint_id")
                        .and_then(Value::as_str)
                        .is_none_or(|cid| cid == checkpoint_id)
                {
                    result
                        .get("manifest_sha256")
                        .and_then(Value::as_str)
                        .or(late_manifest_sha256.as_deref())
                } else {
                    None
                };
                self.cleanup_expired_capture(
                    &checkpoint_id,
                    &backend,
                    runtime_name.as_deref(),
                    manifest,
                );
            }
            ExpiredCheckpointOp::Download {
                checkpoint_id,
                deadline,
                ..
            } => {
                self.cleanup_expired_download_with_deadline(&checkpoint_id, Some(deadline));
            }
            ExpiredCheckpointOp::Delete {
                checkpoint_id,
                deadline,
                ..
            } => {
                self.finish_expired_delete(&checkpoint_id, result, error, Some(deadline));
            }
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
        let protected_checkpoint_runs: HashSet<&str> = self
            .pending_worker_rpcs
            .values()
            .flat_map(|rpc| {
                let from_recipient = match &rpc.recipient {
                    WorkerRpcRecipient::MarkedCapture { run_id, .. } => Some(run_id.as_str()),
                    _ => None,
                };
                let from_kind = match &rpc.kind {
                    WorkerRpcKind::CheckpointCapture(pending) => Some(pending.run.as_str()),
                    _ => None,
                };
                from_recipient.into_iter().chain(from_kind)
            })
            .collect();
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
                || protected_checkpoint_runs.contains(id.as_str())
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
            self.run_kernel_generations.remove(id);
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
        // Serialize ALL saves (in-place and Save As) against `drive::open_drive_notebook` and
        // `Client::open` using the shared registry lock.
        let _registry = client::registry_lock(&self.config.root)?;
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
        if session_records_recent_paths() && !self.branch.child() {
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
            // Delete the recovery journal FIRST so a failed discard never erases `unknown_runs`.
            self.journal.clear(&self.recovery_path)?;
            self.unknown_runs.clear();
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
        self.record_all_current_revisions();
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
        self.draft_generation += 1;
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
        let output_index = if kind == "run_output" {
            run.and_then(|id| self.runs.get(id))
                .and_then(|r| r.outputs.len().checked_sub(1))
        } else {
            None
        };
        let legacy_actor = actor.as_ref().map(|actor| actor.id.clone());
        let actor = actor.or_else(|| {
            run.and_then(|id| {
                let run_ref = self.runs.get(id)?;
                let kind = self
                    .run_actor_kinds
                    .get(id)
                    .copied()
                    .unwrap_or(ActorKind::Cli);
                Some(Actor {
                    id: run_ref.actor.clone(),
                    kind,
                })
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
        let run = run.and_then(|id| {
            let run = self.runs.get(id)?;
            Some(if output_index.is_some() {
                RunChange::Output {
                    id: id.into(),
                    outputs: Self::run_output_range(run),
                }
            } else {
                RunChange::Upsert {
                    run: self.run_state(run),
                }
            })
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
                    expected_revision: None,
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
                    expected_revision: None,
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
                    expected_revision: None,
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
        // Restoring deleted cells strictly advances their revisions (1 -> 2) while leaving
        // untouched cell 2 at rev 1 so stale rev-1 mutations cannot hit resurrected cells.
        let expected_after_delete_undo =
            vec![(all[0].0.clone(), 2), (all[1].0.clone(), 2), all[2].clone()];
        assert_eq!(session.structure_key(), expected_after_delete_undo);
        assert!(
            session
                .request(edit(selected.clone(), BlockAction::Delete), "mac")
                .is_err(),
            "stale rev-1 block selection must be rejected after delete+undo"
        );
        let selected_v2 = expected_after_delete_undo[..2].to_vec();
        session
            .request(
                edit(
                    selected_v2.clone(),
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
        assert_eq!(session.structure_key(), expected_after_delete_undo);
        session
            .request(
                edit(
                    selected_v2.clone(),
                    BlockAction::Convert { to: CellKind::Sql },
                ),
                "mac",
            )
            .unwrap();
        assert!(
            session
                .request(edit(selected_v2, BlockAction::Delete), "mac")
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
                    sequence: Some(prompt.sequence),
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
                    client_id: None,
                    sequence: None,
                    kernel_generation: None,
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
        session
            .ensure_drive_pull_safe(&nb_path, false, "editor-1")
            .unwrap();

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
        let err = session
            .ensure_drive_pull_safe(&nb_path, false, "editor-1")
            .unwrap_err();
        assert!(err.message.contains("unsaved notebook edits"));
        session
            .ensure_drive_pull_safe(&nb_path, true, "editor-1")
            .unwrap();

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
        let err = session
            .ensure_drive_pull_safe(&nb_path, false, "editor-1")
            .unwrap_err();
        assert!(err.message.contains("drafts"));
        // Same editor may discard its own draft, while a different editor MUST be refused.
        session
            .ensure_drive_pull_safe(&nb_path, true, "editor-1")
            .unwrap();
        let other_err = session
            .ensure_drive_pull_safe(&nb_path, true, "editor-2")
            .unwrap_err();
        assert!(other_err.message.contains("another editor"));

        // Unclaimed recovered drafts ALWAYS block pull (even with discard_local=true) until
        // explicitly resolved.
        session.recovered_drafts.push(Draft {
            cell: None,
            base_revision: None,
            base: String::new(),
            source: "recovered".into(),
        });
        let err = session
            .ensure_drive_pull_safe(&nb_path, false, "editor-1")
            .unwrap_err();
        assert!(err.message.contains("recovered drafts"));
        let err = session
            .ensure_drive_pull_safe(&nb_path, true, "editor-1")
            .unwrap_err();
        assert!(err.message.contains("recovered drafts"));

        // Active / pending runs ALWAYS block pull, even with discard_local=true.
        session.pending.push_back("pending-run".into());
        let err = session
            .ensure_drive_pull_safe(&nb_path, false, "editor-1")
            .unwrap_err();
        assert!(err.message.contains("active or queued runs"));
        let err = session
            .ensure_drive_pull_safe(&nb_path, true, "editor-1")
            .unwrap_err();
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
        let err = session
            .ensure_drive_pull_safe(&nb_path, false, "editor-1")
            .unwrap_err();
        assert_eq!(err.cause, Some(ErrorCause::FileChanged));
        let err = session
            .ensure_drive_pull_safe(&nb_path, true, "editor-1")
            .unwrap_err();
        assert_eq!(err.cause, Some(ErrorCause::FileChanged));

        // Reload after pull updates notebook, clears undo/redo/kept and requesting actor's drafts,
        // and keeps saved == revision.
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
        let (reloaded_nb, reloaded_hash) = storage::read_notebook(&nb_path).unwrap();
        session
            .reload_after_drive_pull(reloaded_nb, reloaded_hash, outcome, None, "editor-1")
            .unwrap();
        assert_eq!(session.notebook.cells.len(), 1);
        assert_eq!(session.notebook.cells[0].source, "x = 'external'");
        assert_eq!(session.revision, session.saved);
        assert!(session.undo_stack.is_empty());
        assert!(session.redo_stack.is_empty());
        assert!(session.kept.is_empty());
        assert!(session.drafts.is_empty());
        // Unclaimed recovered drafts are NEVER unconditionally cleared by reload_after_drive_pull!
        assert_eq!(session.recovered_drafts.len(), 1);
        assert_eq!(session.recovered_drafts[0].source, "recovered");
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
            crate::colab::RuntimeProbe::AmbiguousError("HTTP 503 Service Unavailable".into()),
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
        assert!(
            after_prune
                .notice
                .as_deref()
                .unwrap_or("")
                .contains("Permanently deleted local checkpoint")
        );
        assert!(!frozen_path.exists());
    }

    #[test]
    fn drive_push_mid_upload_save_b_stays_dirty_and_save_as_does_not_contaminate() {
        let dir = tempfile::tempdir().unwrap();
        let path_a = storage::absolute(&dir.path().join("a.tb")).unwrap();
        let path_b = storage::absolute(&dir.path().join("b.tb")).unwrap();
        let mut nb_a = Notebook {
            cells: vec![StoredCell::new("x = 'A'".into())],
            ..Notebook::default()
        };
        let sha_a = storage::write_notebook(&path_a, &mut nb_a).unwrap();
        crate::drive::save_manifest(
            &path_a,
            &crate::drive::DriveSyncManifest {
                file_id: "1FileIdA123456".into(),
                name: "a.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-1".into()),
                remote_modified_time: Some("2026-12-05T10:00:00Z".into()),
                last_synced_at: Some("2026-12-05T10:00:00Z".into()),
                last_synced_sha256: Some("old".into()),
                conflict: false,
                conflict_message: None,
            },
        )
        .unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(path_a.clone()), tx);

        // 1. Stage push A, then edit & save B to path_a mid-upload.
        let staged_a = crate::drive::stage_drive_push(&path_a).unwrap();
        assert_eq!(staged_a.source_sha256(), sha_a);
        let cell_id = session.notebook.cells[0].id.clone();
        session
            .request(
                Request::Edit {
                    cell: cell_id,
                    revision: 1,
                    source: "x = 'B'".into(),
                    run: None,
                },
                "cli",
            )
            .unwrap();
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
        let outcome_a = crate::drive::finalize_drive_push(
            staged_a,
            serde_json::json!({
                "file": {
                    "id": "1FileIdA123456",
                    "name": "a.ipynb",
                    "headRevisionId": "rev-2",
                    "modifiedTime": "2026-12-05T10:05:00Z"
                }
            }),
        )
        .unwrap();

        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        session.drive_sync_in_flight = true;
        session.on_async(AsyncResult::DrivePush {
            actor: "cli".into(),
            path: path_a.clone(),
            result: Ok(outcome_a),
            respond: resp_tx,
        });
        let Reply::DriveSynced(reply_outcome) = resp_rx.recv().unwrap() else {
            panic!("expected DriveSynced");
        };
        // Save B must stay marked Dirty (unsynced) and pull without discard_local must refuse.
        assert_eq!(
            reply_outcome.drive.state,
            crate::drive::DriveSyncState::Dirty
        );
        assert_eq!(
            session.drive.as_ref().map(|d| d.state),
            Some(crate::drive::DriveSyncState::Dirty)
        );
        let manifest_after = crate::drive::load_manifest(&path_a).unwrap().unwrap();
        assert_eq!(
            manifest_after.last_synced_sha256.as_deref(),
            Some(sha_a.as_str())
        );
        assert!(crate::drive::ensure_pull_safe_on_disk(&path_a, &manifest_after).is_err());

        // 2. Stage push on path_a, mark sync in-flight with an operation_id, then Save As to
        //    unlinked path_b mid-upload while a subscriber is following stream events.
        let staged_for_save_as = crate::drive::stage_drive_push(&path_a).unwrap();
        session.drive_sync_in_flight = true;
        session.drive_sync_operation_id = Some("op-save-as-push-1".into());
        session.emit("drive_sync_started", None, Some("cli"), None);
        session
            .request(
                Request::Save {
                    revision: session.revision,
                    path: Some(path_b.clone()),
                    overwrite: false,
                    strip_outputs: false,
                },
                "cli",
            )
            .unwrap();
        assert_eq!(session.config.path.as_ref(), Some(&path_b));
        assert!(session.drive.is_none());
        // Subscriber catches up right after `notebook_saved`: observes path_b + in-flight sync.
        let seq_after_save_as = session.sequence;
        let state_after_save_as = session.state();
        assert_eq!(state_after_save_as.path.as_ref(), Some(&path_b));
        assert!(state_after_save_as.drive.is_none());
        assert!(state_after_save_as.drive_sync_in_flight);
        assert_eq!(
            state_after_save_as.drive_sync_operation_id.as_deref(),
            Some("op-save-as-push-1")
        );

        let outcome_old_path = crate::drive::finalize_drive_push(
            staged_for_save_as,
            serde_json::json!({
                "file": {
                    "id": "1FileIdA123456",
                    "name": "a.ipynb",
                    "headRevisionId": "rev-3",
                    "modifiedTime": "2026-12-05T10:10:00Z"
                }
            }),
        )
        .unwrap();
        let (resp_tx2, resp_rx2) = mpsc::sync_channel(1);
        session.on_async(AsyncResult::DrivePush {
            actor: "cli".into(),
            path: path_a,
            result: Ok(outcome_old_path),
            respond: resp_tx2,
        });
        assert!(matches!(resp_rx2.recv().unwrap(), Reply::DriveSynced(_)));
        // Save As destination path_b must NOT be contaminated with path_a's Drive state, AND
        // the subscriber that received `notebook_saved` MUST receive a finish state-change event
        // clearing `drive_sync_in_flight` and `drive_sync_operation_id` for path_b!
        assert!(session.drive.is_none());
        assert_eq!(session.config.path.as_ref(), Some(&path_b));
        assert!(
            session.sequence > seq_after_save_as,
            "DrivePush completion after Save As MUST emit a state-change event"
        );
        match session.read_stream(seq_after_save_as) {
            stream::Batch::Frames { frames, .. } => {
                let last_bytes = frames.last().expect("expected finish change frame");
                let frame: SubscriptionFrame = serde_json::from_slice(last_bytes).unwrap();
                let SubscriptionFrame::Change(change) = frame else {
                    panic!("expected SubscriptionFrame::Change");
                };
                let st = change
                    .state
                    .as_ref()
                    .expect("expected updated SessionState");
                assert_eq!(st.path.as_ref(), Some(&path_b));
                assert!(st.drive.is_none());
                assert!(!st.drive_sync_in_flight);
                assert_eq!(st.drive_sync_operation_id, None);
            }
            stream::Batch::Projection(proj) => {
                assert_eq!(proj.state.path.as_ref(), Some(&path_b));
                assert!(proj.state.drive.is_none());
                assert!(!proj.state.drive_sync_in_flight);
                assert_eq!(proj.state.drive_sync_operation_id, None);
            }
            stream::Batch::Resumed(_) => {
                panic!("expected finish state event for subscriber, got Resumed")
            }
        }
    }

    #[test]
    fn confirmed_drive_pull_aborts_if_draft_created_mid_download() {
        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("pull_draft.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        let initial_sha = storage::write_notebook(&nb_path, &mut initial).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);
        session.file_hash = Some(initial_sha);

        // Attach editor and create draft D1 before confirming discard_local=true pull.
        session
            .request(
                Request::AttachAs {
                    kind: ActorKind::Mac,
                },
                "ed-1",
            )
            .unwrap();
        let cell_id = session.notebook.cells[0].id.clone();
        session
            .request(
                Request::Draft {
                    draft: Some(Draft {
                        cell: Some(cell_id.clone()),
                        base_revision: Some(1),
                        base: "x = 1".into(),
                        source: "x = 'draft-1'".into(),
                    }),
                },
                "ed-1",
            )
            .unwrap();
        let gen_at_start = session.draft_generation;
        assert!(gen_at_start > 0);
        let expected_rev = session.revision;
        let expected_hash = session.file_hash.clone();

        // While download is in flight, editor submits a NEW post-confirmation draft D2!
        session
            .request(
                Request::Draft {
                    draft: Some(Draft {
                        cell: Some(cell_id.clone()),
                        base_revision: Some(1),
                        base: "x = 1".into(),
                        source: "x = 'post-confirm-draft-2'".into(),
                    }),
                },
                "ed-1",
            )
            .unwrap();
        assert_ne!(session.draft_generation, gen_at_start);

        let remote_nb = Notebook {
            cells: vec![StoredCell::new("x = 'remote'".into())],
            ..Notebook::default()
        };
        let staged = crate::drive::test_stage_drive_pull(&nb_path, &remote_nb, "rev-2").unwrap();
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        session.drive_sync_in_flight = true;
        session.on_async(AsyncResult::DrivePull {
            actor: "cli".into(),
            path: nb_path.clone(),
            discard_local: true,
            expected_revision: expected_rev,
            expected_file_hash: expected_hash,
            expected_draft_generation: gen_at_start,
            result: Ok(staged),
            respond: resp_tx,
        });
        let Reply::Error { code, message, .. } = resp_rx.recv().unwrap() else {
            panic!("expected conflict error aborting pull");
        };
        assert_eq!(code, "conflict");
        assert!(message.contains("drafts changed"), "{message}");
        // Disk notebook and post-confirmation draft D2 MUST both be preserved!
        let (on_disk, _) = storage::read_notebook(&nb_path).unwrap();
        assert_eq!(on_disk.cells[0].source, "x = 1");
        assert_eq!(
            session.drafts.get("ed-1").map(|d| d.source.as_str()),
            Some("x = 'post-confirm-draft-2'")
        );

        // Multi-editor protection: another actor ("ed-2") cannot discard "ed-1"'s active draft even with fresh expectations.
        let staged_other =
            crate::drive::test_stage_drive_pull(&nb_path, &remote_nb, "rev-2b").unwrap();
        let (resp_tx_other, resp_rx_other) = mpsc::sync_channel(1);
        session.drive_sync_in_flight = true;
        session.on_async(AsyncResult::DrivePull {
            actor: "ed-2".into(),
            path: nb_path.clone(),
            discard_local: true,
            expected_revision: session.revision,
            expected_file_hash: session.file_hash.clone(),
            expected_draft_generation: session.draft_generation,
            result: Ok(staged_other),
            respond: resp_tx_other,
        });
        let Reply::Error { code, message, .. } = resp_rx_other.recv().unwrap() else {
            panic!("expected conflict refusing cross-editor draft discard");
        };
        assert_eq!(code, "conflict");
        assert!(message.contains("another editor"), "{message}");
        assert_eq!(
            session.drafts.get("ed-1").map(|d| d.source.as_str()),
            Some("x = 'post-confirm-draft-2'")
        );

        // Positive case: when the draft owner ("ed-1") pulls with unchanged draft_generation, discard_local=true succeeds and clears its draft.
        let staged_ok = crate::drive::test_stage_drive_pull(&nb_path, &remote_nb, "rev-3").unwrap();
        let (resp_tx2, resp_rx2) = mpsc::sync_channel(1);
        session.drive_sync_in_flight = true;
        session.on_async(AsyncResult::DrivePull {
            actor: "ed-1".into(),
            path: nb_path.clone(),
            discard_local: true,
            expected_revision: session.revision,
            expected_file_hash: session.file_hash.clone(),
            expected_draft_generation: session.draft_generation,
            result: Ok(staged_ok),
            respond: resp_tx2,
        });
        assert!(matches!(resp_rx2.recv().unwrap(), Reply::DriveSynced(_)));
        assert_eq!(session.notebook.cells[0].source, "x = 'remote'");
        assert!(session.drafts.is_empty());
    }

    #[test]
    fn drive_pull_bumps_unchanged_cell_revision_and_rejects_stale_edits() {
        let dir = tempfile::tempdir().unwrap();
        for filename in ["same_rev.tb", "same_rev.ipynb"] {
            let nb_path = dir.path().join(filename);
            let mut local_cell = StoredCell::new("x = 'old'".into());
            local_cell.id = "cell-fixed-1".into();
            local_cell.set_source_revision(1);
            let mut local_nb = Notebook {
                cells: vec![local_cell],
                ..Notebook::default()
            };
            let sha = storage::write_notebook(&nb_path, &mut local_nb).unwrap();
            crate::drive::save_manifest(
                &nb_path,
                &crate::drive::DriveSyncManifest {
                    file_id: "1SameRevId1234".into(),
                    name: "same_rev.ipynb".into(),
                    web_view_link: None,
                    head_revision_id: Some("rev-1".into()),
                    remote_modified_time: None,
                    last_synced_at: None,
                    last_synced_sha256: Some(sha),
                    conflict: false,
                    conflict_message: None,
                },
            )
            .unwrap();

            let (tx, _rx) = mpsc::channel();
            let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);
            assert_eq!(session.revisions["cell-fixed-1"], 1);

            // Simulate remote Colab edit with SAME cell ID and source_revision still 1!
            let mut remote_cell = StoredCell::new("x = 'pulled_from_colab'".into());
            remote_cell.id = "cell-fixed-1".into();
            remote_cell.set_source_revision(1);
            let remote_nb = Notebook {
                cells: vec![remote_cell],
                ..Notebook::default()
            };
            let staged =
                crate::drive::test_stage_drive_pull(&nb_path, &remote_nb, "rev-2").unwrap();
            let (resp_tx, resp_rx) = mpsc::sync_channel(1);
            session.drive_sync_in_flight = true;
            session.on_async(AsyncResult::DrivePull {
                actor: "cli".into(),
                path: nb_path.clone(),
                discard_local: false,
                expected_revision: session.revision,
                expected_file_hash: session.file_hash.clone(),
                expected_draft_generation: session.draft_generation,
                result: Ok(staged),
                respond: resp_tx,
            });
            let Reply::DriveSynced(outcome) = resp_rx.recv().unwrap() else {
                panic!("expected DriveSynced");
            };
            assert_eq!(outcome.drive.state, crate::drive::DriveSyncState::Synced);
            assert_eq!(session.notebook.cells[0].source, "x = 'pulled_from_colab'");
            assert_eq!(session.revisions["cell-fixed-1"], 2);

            // Stale editor holding revision 1 MUST be rejected instead of overwriting pulled code!
            let err = session
                .request(
                    Request::Edit {
                        cell: "cell-fixed-1".into(),
                        revision: 1,
                        source: "x = 'stale_overwrite'".into(),
                        run: None,
                    },
                    "stale-editor",
                )
                .unwrap_err();
            assert_eq!(err.cause, Some(ErrorCause::CellChanged));
            assert_eq!(session.notebook.cells[0].source, "x = 'pulled_from_colab'");

            // Bumped revision is also persisted to disk and matches manifest hash.
            let (reloaded_disk, disk_sha) = storage::read_notebook(&nb_path).unwrap();
            assert_eq!(reloaded_disk.cells[0].source_revision(), 2);
            assert_eq!(session.file_hash.as_deref(), Some(disk_sha.as_str()));
        }
    }

    #[test]
    fn drive_pull_manifest_failure_still_reloads_session_and_reports_error() {
        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("manifest_err_pull.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 'before'".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);

        // Stage pull, then block manifest writing by creating a directory at the manifest path.
        let remote_nb = Notebook {
            cells: vec![StoredCell::new("x = 'after_pull'".into())],
            ..Notebook::default()
        };
        let staged = crate::drive::test_stage_drive_pull(&nb_path, &remote_nb, "rev-2").unwrap();
        let manifest_path = crate::drive::manifest_path_for(&nb_path).unwrap();
        fs::create_dir_all(&manifest_path).unwrap();

        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        session.drive_sync_in_flight = true;
        session.on_async(AsyncResult::DrivePull {
            actor: "cli".into(),
            path: nb_path.clone(),
            discard_local: false,
            expected_revision: session.revision,
            expected_file_hash: session.file_hash.clone(),
            expected_draft_generation: session.draft_generation,
            result: Ok(staged),
            respond: resp_tx,
        });
        let reply = resp_rx.recv().unwrap();
        let Reply::DriveSyncCommittedWithError {
            ref outcome,
            ref message,
        } = reply
        else {
            panic!("expected DriveSyncCommittedWithError on manifest failure, got {reply:?}");
        };
        assert_eq!(outcome.local_path, storage::absolute(&nb_path).unwrap());
        assert_ne!(outcome.drive.state, crate::drive::DriveSyncState::Synced);
        assert!(message.contains("sync manifest failed"), "{message}");
        let checked_err = reply.checked().unwrap_err();
        let refusal = checked_err
            .downcast_ref::<SessionRefusal>()
            .expect("checked() must map DriveSyncCommittedWithError to SessionRefusal");
        assert_eq!(refusal.code, "drive_sync_incomplete");
        assert!(refusal.message.contains("sync manifest failed"));

        // Session MUST have reloaded the replaced notebook and updated file_hash to match disk!
        assert_eq!(session.notebook.cells[0].source, "x = 'after_pull'");
        let (_, disk_hash) = storage::read_notebook(&nb_path).unwrap();
        assert_eq!(session.file_hash.as_deref(), Some(disk_hash.as_str()));
        // Drive sync status MUST NOT be fabricated as `Synced` and MUST NOT emit `drive_synced`!
        let drive_meta = session
            .snapshot()
            .drive
            .expect("drive status present after manifest failure");
        assert_ne!(
            drive_meta.state,
            crate::drive::DriveSyncState::Synced,
            "failed manifest write must never fabricate Synced status: {drive_meta:?}"
        );
        assert!(
            drive_meta
                .message
                .as_deref()
                .is_some_and(|m| m.contains("manifest failed")),
            "expected failure message in drive status: {drive_meta:?}"
        );
        assert!(
            !session
                .events
                .iter()
                .any(|e| e.event.kind == "drive_synced"),
            "must NOT publish successful drive_synced event when manifest write fails"
        );
        assert!(
            session
                .events
                .iter()
                .any(|e| e.event.kind == "drive_sync_failed"),
            "expected drive_sync_failed event"
        );
        // Subsequent Save succeeds cleanly instead of failing with FileChanged.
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
    }

    #[test]
    fn approved_checkpoint_review_blocks_concurrent_reject_turn_end_and_settles_early_failure() {
        use crate::guided::{Action, BranchProposal, Decision, Mode, Policy, Submission};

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
                        "size_bytes": 512,
                    },
                    "error": None,
                })
"#;
        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("review_cp.tb");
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
        session.worker =
            Some(Worker::start_with_script(&python, dir.path(), mock_script, wtx).unwrap());

        // Execute a cell so checkpoint capture has a valid last run.
        let Reply::Run(_) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "x = 1".into(),
                    index: None,
                    run: Some("r-cp".into()),
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        session.advance();
        let Message::Worker(g, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!();
        };
        session.on_worker(g, ev);

        // Submit checkpoint review.
        let Reply::Review(review) = session
            .request(
                Request::SubmitReview {
                    item: Submission {
                        turn: "turn-cp-1".into(),
                        request_id: "req-cp-1".into(),
                        policy: Policy {
                            mode: Mode::Explore,
                            explore_turbo: false,
                            live_turbo: false,
                        },
                        anchor: None,
                        action: Action::Branch {
                            proposal: BranchProposal::CreateCheckpoint {
                                names: vec!["x".into()],
                            },
                        },
                    },
                },
                "agent:1",
            )
            .unwrap()
        else {
            panic!();
        };

        // Approve checkpoint -> capture is now in-flight and review is reserved in-progress!
        let (approve_tx, approve_rx) = mpsc::sync_channel(1);
        let (_s1, s1_rx) = mpsc::channel();
        session.handle_request_message(
            Envelope {
                version: 1,
                actor: "user".into(),
                request: Request::ResolveReview {
                    id: review.id.clone(),
                    decision: Decision::Allow,
                },
            },
            approve_tx,
            s1_rx,
        );
        assert!(session.has_checkpoint_in_flight());
        assert!(session.guided.pending().is_empty());

        // Concurrent Reject while capture is in flight MUST be rejected!
        let reject_err = session
            .request(
                Request::ResolveReview {
                    id: review.id.clone(),
                    decision: Decision::Reject,
                },
                "user",
            )
            .unwrap_err();
        assert!(reject_err.message.contains("already being resolved"));

        // Concurrent EndAgentTurn(cancel: true) while capture is in flight MUST NOT flip to Reject!
        session
            .request(
                Request::EndAgentTurn {
                    turn: "turn-cp-1".into(),
                    cancel: true,
                },
                "agent:1",
            )
            .unwrap();
        assert_eq!(session.guided.review(&review.id).unwrap().decision, None);

        // Complete capture -> single final decision Allow!
        let Message::Worker(g, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!();
        };
        session.on_worker(g, ev);
        assert!(matches!(
            approve_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            Reply::Branch(_)
        ));
        // Replay with same request_id confirms single final decision Allow.
        let Reply::Review(replayed) = session
            .request(
                Request::SubmitReview {
                    item: Submission {
                        turn: "turn-cp-1".into(),
                        request_id: "req-cp-1".into(),
                        policy: Policy {
                            mode: Mode::Explore,
                            explore_turbo: false,
                            live_turbo: false,
                        },
                        anchor: None,
                        action: Action::Branch {
                            proposal: BranchProposal::CreateCheckpoint {
                                names: vec!["x".into()],
                            },
                        },
                    },
                },
                "agent:1",
            )
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(replayed.decision, Some(Decision::Allow));

        // Early approval failure (worker unavailable) settles review immediately as Reject!
        session.worker = None;
        let Reply::Review(review2) = session
            .request(
                Request::SubmitReview {
                    item: Submission {
                        turn: "turn-cp-2".into(),
                        request_id: "req-cp-2".into(),
                        policy: Policy {
                            mode: Mode::Explore,
                            explore_turbo: false,
                            live_turbo: false,
                        },
                        anchor: None,
                        action: Action::Branch {
                            proposal: BranchProposal::CreateCheckpoint {
                                names: vec!["x".into()],
                            },
                        },
                    },
                },
                "agent:1",
            )
            .unwrap()
        else {
            panic!();
        };
        let (fail_tx, fail_rx) = mpsc::sync_channel(1);
        let (_s2, s2_rx) = mpsc::channel();
        session.handle_request_message(
            Envelope {
                version: 1,
                actor: "user".into(),
                request: Request::ResolveReview {
                    id: review2.id.clone(),
                    decision: Decision::Allow,
                },
            },
            fail_tx,
            s2_rx,
        );
        assert!(matches!(fail_rx.recv().unwrap(), Reply::Error { .. }));
        assert_eq!(
            session.guided.review(&review2.id).unwrap().decision,
            Some(Decision::Reject),
            "early checkpoint prep failure must settle review immediately instead of hanging 30m"
        );
    }

    #[test]
    fn abandoned_colab_allocation_deleted_on_stop_deadline_expiry_and_drop() {
        let dir = tempfile::tempdir().unwrap();
        let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let make_hook = |log: Arc<std::sync::Mutex<Vec<String>>>| {
            move |name: &str| {
                log.lock().unwrap().push(name.to_owned());
                Ok(name.to_owned())
            }
        };

        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/paid-test".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: None,
        };

        // 1. Session stopping before BackendSwitched arrives deletes confirmed allocation.
        {
            let (tx, _rx) = mpsc::channel();
            let mut session = dummy_session_with(dir.path(), None, tx);
            session.stop = true;
            let (wtx, wrx) = mpsc::channel();
            let worker = Worker::start(&real_py, dir.path(), wtx).unwrap();
            let alloc = crate::colab::OwnedColabAllocation::new_with_hook(
                "runtimes/paid-on-stop",
                make_hook(deleted.clone()),
            );
            let (resp_tx, resp_rx) = mpsc::sync_channel(1);
            session.on_async(AsyncResult::BackendSwitched {
                actor: "cli".into(),
                deadline: Instant::now() + Duration::from_secs(60),
                result: Ok(PreparedBackendSwitch {
                    backend: colab_backend.clone(),
                    worker,
                    rx: wrx,
                    allocation: Some(alloc),
                    discovered_python: None,
                }),
                deferred_cleanup: None,
                respond: resp_tx,
            });
            let Reply::Error { message, .. } = resp_rx.recv().unwrap() else {
                panic!("expected stop error");
            };
            assert!(
                message.contains("confirmed deletion") && message.contains("runtimes/paid-on-stop"),
                "{message}"
            );
            assert!(!session.backend.is_colab());
        }

        // 2. Expired deadline rejects late installation immediately with cleanup pending +
        // manual stop command, tracks release thread, and publishes final cleanup result!
        {
            let (tx, rx) = mpsc::channel();
            let mut session = dummy_session_with(dir.path(), None, tx);
            let (wtx, wrx) = mpsc::channel();
            let worker = Worker::start(&real_py, dir.path(), wtx).unwrap();
            let alloc = crate::colab::OwnedColabAllocation::new_with_hook(
                "runtimes/paid-on-deadline",
                make_hook(deleted.clone()),
            );
            let (resp_tx, resp_rx) = mpsc::sync_channel(1);
            session.on_async(AsyncResult::BackendSwitched {
                actor: "cli".into(),
                deadline: Instant::now() - Duration::from_secs(1),
                result: Ok(PreparedBackendSwitch {
                    backend: colab_backend.clone(),
                    worker,
                    rx: wrx,
                    allocation: Some(alloc),
                    discovered_python: None,
                }),
                deferred_cleanup: None,
                respond: resp_tx,
            });
            let Reply::Error { message, .. } = resp_rx.recv().unwrap() else {
                panic!("expected timeout error");
            };
            assert!(
                message.contains("timed out")
                    && message.contains("cleanup pending")
                    && message.contains("runtimes/paid-on-deadline")
                    && message.contains("turbobook colab stop runtimes/paid-on-deadline"),
                "{message}"
            );
            assert!(!session.backend.is_colab());
            session.join_background_tasks();
            if let Ok(Message::Async(res)) = rx.recv_timeout(Duration::from_secs(2)) {
                session.on_async(*res);
            }
            assert!(
                session
                    .events
                    .iter()
                    .any(|e| e.event.kind == "colab_cleanup_completed"),
                "expected colab_cleanup_completed event after background release"
            );
        }

        // 3. Unread BackendSwitched dropped when channel closes releases confirmed allocation.
        {
            let (wtx, wrx) = mpsc::channel();
            let worker = Worker::start(&real_py, dir.path(), wtx).unwrap();
            let alloc = crate::colab::OwnedColabAllocation::new_with_hook(
                "runtimes/paid-on-drop",
                make_hook(deleted.clone()),
            );
            let prepared = PreparedBackendSwitch {
                backend: colab_backend,
                worker,
                rx: wrx,
                allocation: Some(alloc),
                discovered_python: None,
            };
            drop(prepared);
        }

        let logged = deleted.lock().unwrap().clone();
        assert!(
            logged.iter().any(|s| s == "runtimes/paid-on-stop"),
            "{logged:?}"
        );
        assert!(
            logged.iter().any(|s| s == "runtimes/paid-on-deadline"),
            "{logged:?}"
        );
        assert!(
            logged.iter().any(|s| s == "runtimes/paid-on-drop"),
            "{logged:?}"
        );
    }

    #[test]
    fn consecutive_stdin_prompts_advance_sequence_and_reject_stale_reply() {
        let mock_script = r#"
import json, os, socket, sys

def send(sock, obj):
    sock.sendall((json.dumps(obj) + "\n").encode("utf-8"))

with socket.socket(fileno=int(sys.argv[1])) as sock:
    send(sock, {"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024})
    replies = []
    with sock.makefile("rb") as ch:
        while line := ch.readline():
            msg = json.loads(line)
            cmd = msg["command"]
            if cmd == "execute":
                send(sock, {"event": "stdin_request", "run": msg["run"], "prompt": "Password: ", "password": True})
            elif cmd == "stdin_reply":
                replies.append(msg["text"])
                if len(replies) == 1:
                    send(sock, {"event": "stdin_request", "run": msg["run"], "prompt": "Username: ", "password": False})
                else:
                    send(sock, {"event": "output", "run": msg["run"], "output": {"type": "stdout", "text": "|".join(replies)}})
                    send(sock, {"event": "finished", "run": msg["run"], "outcome": "succeeded", "rss_bytes": 1024})
"#;
        let dir = tempfile::tempdir().unwrap();
        let python = client::resolve_python(None, dir.path()).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx.clone());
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
        session.worker =
            Some(Worker::start_with_script(&python, dir.path(), mock_script, wtx).unwrap());

        let Reply::Run(run) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "getpass(); input()".into(),
                    index: None,
                    run: Some("stdin-2".into()),
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        session.advance();

        // Prompt 1 (password, seq=1).
        let Message::Worker(g, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!();
        };
        session.on_worker(g, ev);
        let p1 = session.snapshot().stdin_prompt.unwrap();
        assert_eq!(p1.sequence, 1);
        assert!(p1.password);
        session
            .request(
                Request::StdinReply {
                    run: run.id.clone(),
                    text: "s3cr3t".into(),
                    sequence: Some(1),
                },
                "cli",
            )
            .unwrap();

        // Prompt 2 (plain text, seq=2) on the SAME run.
        let Message::Worker(g, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!();
        };
        session.on_worker(g, ev);
        let p2 = session.snapshot().stdin_prompt.unwrap();
        assert_eq!(p2.sequence, 2);
        assert!(!p2.password);

        // Stale reply carrying sequence 1 MUST be rejected!
        let stale_err = session
            .request(
                Request::StdinReply {
                    run: run.id.clone(),
                    text: "s3cr3t".into(),
                    sequence: Some(1),
                },
                "cli",
            )
            .unwrap_err();
        assert!(stale_err.message.contains("stdin prompt has changed"));
        assert_eq!(session.snapshot().stdin_prompt.unwrap().sequence, 2);

        // Matching sequence 2 succeeds and finishes the run cleanly.
        session
            .request(
                Request::StdinReply {
                    run: run.id.clone(),
                    text: "ada".into(),
                    sequence: Some(2),
                },
                "cli",
            )
            .unwrap();
        for _ in 0..2 {
            let Message::Worker(g, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
                panic!();
            };
            session.on_worker(g, ev);
        }
        assert_eq!(
            session.runs[&run.id].outputs[0].text.as_deref(),
            Some("s3cr3t|ada")
        );
    }

    #[test]
    fn stale_socket_and_failed_checkpoint_commit_do_not_wedge_live_session() {
        use crate::branches::{BranchRequest, CheckpointInfo};

        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("stale_sock.tb");
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
        session.init_family().unwrap();

        let branch_dir = dir.path().join("branches");
        let mut family_path = None;
        for entry in fs::read_dir(&branch_dir).unwrap() {
            let proj = entry.unwrap().path();
            if proj.is_dir() {
                for fam in fs::read_dir(&proj).unwrap() {
                    let candidate = fam.unwrap().path().join("family.json");
                    if candidate.is_file() {
                        family_path = Some(candidate);
                    }
                }
            }
        }
        let family_path = family_path.unwrap();
        let mut raw_family: Value =
            serde_json::from_slice(&fs::read(&family_path).unwrap()).unwrap();
        let branch_id = raw_family["nodes"][0]["info"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        // Create a stale dead Unix socket file on disk (listener dropped without unlinking).
        let dead_session = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let dead_sock = client::session_socket(dir.path(), dead_session);
        {
            let listener = UnixListener::bind(&dead_sock).unwrap();
            drop(listener);
        }
        assert!(dead_sock.exists(), "stale socket file remains on disk");

        // Inject two checkpoints:
        // cp1 owned by dead_session with stale socket file;
        // cp2 owned by CURRENT live session simulating leftover pending_op after failed commit.
        for (cp_id, owner_session, kind) in [
            ("11111111111111111111111111111111", dead_session, "deleting"),
            (
                "22222222222222222222222222222222",
                session.config.id.as_str(),
                "downloading",
            ),
        ] {
            let frozen = family_path.parent().unwrap().join(format!("{cp_id}.tb"));
            let mut nb = session.notebook.clone();
            let ctx = storage::write_notebook(&frozen, &mut nb).unwrap();
            raw_family["points"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "info": CheckpointInfo {
                        id: cp_id.into(),
                        branch: branch_id.clone(),
                        cell: "c1".into(),
                        run: "r1".into(),
                        created_ms: 1,
                        names: vec!["x".into()],
                        size_bytes: 512,
                        pinned: false,
                        available: true,
                        location: "Colab · T4".into(),
                        downloaded: false,
                        colab: true,
                    },
                    "manifest": "d".repeat(64),
                    "context_hash": ctx,
                    "parent_hash": "e".repeat(64),
                    "backend": {
                        "kind": "colab",
                        "runtime_name": "runtimes/rt-stale",
                        "variant": "VARIANT_GPU",
                        "accelerator": "T4",
                        "shape": "SHAPE_STANDARD",
                        "label": "Colab · T4"
                    },
                    "python": "/usr/bin/python3",
                    "pending_op": {
                        "kind": kind,
                        "session": owner_session
                    }
                }));
        }
        storage::write_json(&family_path, &raw_family).unwrap();

        // Neither stale socket nor leftover self pending_op may wedge PruneCheckpoint!
        for cp_id in [
            "11111111111111111111111111111111",
            "22222222222222222222222222222222",
        ] {
            session
                .request(
                    Request::Branch {
                        action: BranchRequest::PruneCheckpoint {
                            checkpoint: cp_id.into(),
                        },
                    },
                    "cli",
                )
                .expect("stale pending_op must not block prune");
        }
    }

    #[test]
    fn checkpoint_timeout_advances_queued_run_and_cleans_up_late_orphan_files() {
        use crate::branches::BranchRequest;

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
                # Delay long enough for our simulated timeout to fire first, then emit late files.
                time.sleep(0.25)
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
        let nb_path = dir.path().join("cp_timeout.tb");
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
        session.worker =
            Some(Worker::start_with_script(&python, dir.path(), mock_script, wtx).unwrap());

        // Run cell 1 so we can capture a checkpoint.
        let Reply::Run(_) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "x = 1".into(),
                    index: None,
                    run: Some("r1".into()),
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        session.advance();
        let Message::Worker(g, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!();
        };
        session.on_worker(g, ev);

        // Start async checkpoint capture.
        let (cp_tx, cp_rx) = mpsc::sync_channel(1);
        let (_s1, s1_rx) = mpsc::channel();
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
            s1_rx,
        );
        assert!(session.has_checkpoint_in_flight());

        // Record checkpoint_id & force its deadline into the past.
        let (req_id, cp_id) = session
            .pending_worker_rpcs
            .iter()
            .find_map(|(req_id, rpc)| match &rpc.kind {
                WorkerRpcKind::CheckpointCapture(cap) => {
                    Some((req_id.clone(), cap.checkpoint_id.clone()))
                }
                _ => None,
            })
            .unwrap();
        // Queue a new cell while capture is in flight (`branch.waiting == false`).
        let Reply::Run(queued) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "y = 2".into(),
                    index: None,
                    run: Some("r2".into()),
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        session.advance();
        assert!(session.active.is_none(), "queued run waits during capture");

        session
            .pending_worker_rpcs
            .get_mut(&req_id)
            .unwrap()
            .deadline = Instant::now() - Duration::from_secs(1);
        assert!(session.expire_worker_rpcs());
        assert!(matches!(cp_rx.recv().unwrap(), Reply::Error { .. }));
        assert!(session.expired_checkpoints.contains_key(&req_id));

        // Queue advances immediately after expiry (even though branch.waiting was false!).
        session.advance();
        assert_eq!(session.active.as_deref(), Some(queued.id.as_str()));

        // Drain both late WorkerEvent::Checkpoint and cell 2's WorkerEvent::Finished.
        let mut saw_checkpoint = false;
        let mut saw_finished = false;
        for _ in 0..2 {
            let Message::Worker(g, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
                panic!();
            };
            if matches!(ev, WorkerEvent::Checkpoint { .. }) {
                saw_checkpoint = true;
            }
            if matches!(ev, WorkerEvent::Finished { .. }) {
                saw_finished = true;
            }
            session.on_worker(g, ev);
        }
        assert!(saw_checkpoint && saw_finished);
        assert!(session.expired_checkpoints.is_empty());

        // Verify the late unpublished checkpoint directory on disk was cleaned up!
        let branch_dir = dir.path().join("branches");
        for entry in fs::read_dir(&branch_dir).unwrap() {
            let proj = entry.unwrap().path();
            if proj.is_dir() {
                for fam in fs::read_dir(&proj).unwrap() {
                    let orphan = fam.unwrap().path().join("data").join(&cp_id);
                    assert!(
                        !orphan.exists(),
                        "late expired checkpoint left orphan dir: {}",
                        orphan.display()
                    );
                }
            }
        }
    }

    #[test]
    fn marked_checkpoint_capture_runs_async_and_preserves_queue_ordering() {
        use crate::branches::BranchRequest;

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
                time.sleep(0.12)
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
                        "size_bytes": 512,
                    },
                    "error": None,
                })
"#;
        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("marked_async.tb");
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
        session.worker =
            Some(Worker::start_with_script(&python, dir.path(), mock_script, wtx).unwrap());

        let Reply::Cell(c1) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "a = 1".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        let Reply::Cell(c2) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "b = a + 1".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };

        // Mark cell 1 for automatic checkpointing, then queue BOTH cell 1 and cell 2.
        session
            .request(
                Request::Branch {
                    action: BranchRequest::MarkCheckpoint {
                        cell: c1.id.clone(),
                        names: vec!["a".into()],
                    },
                },
                "cli",
            )
            .unwrap();
        let Reply::Run(r1) = session
            .request(
                Request::Run {
                    cell: c1.id,
                    revision: c1.revision,
                    request_id: "m1".into(),
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        let Reply::Run(r2) = session
            .request(
                Request::Run {
                    cell: c2.id,
                    revision: c2.revision,
                    request_id: "m2".into(),
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };

        // Run cell 1 -> Finished dispatches ASYNC marked capture without blocking Ping!
        session.advance();
        assert_eq!(session.active.as_deref(), Some(r1.id.as_str()));
        let Message::Worker(g, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!();
        };
        session.on_worker(g, ev);
        assert!(session.has_checkpoint_in_flight());

        // Ping succeeds immediately while marked capture is in flight, AND cell 2 waits!
        let (ping_tx, ping_rx) = mpsc::sync_channel(1);
        let (_s, s_rx) = mpsc::channel();
        session.handle_request_message(
            Envelope {
                version: 1,
                actor: "cli".into(),
                request: Request::Ping,
            },
            ping_tx,
            s_rx,
        );
        assert_eq!(
            ping_rx.recv_timeout(Duration::from_millis(50)).unwrap(),
            Reply::Ok
        );
        session.advance();
        assert!(
            session.active.is_none(),
            "cell 2 must not execute before marked checkpoint capture finishes"
        );

        // Once marked checkpoint completes, checkpoint is saved AND cell 2 starts cleanly.
        let Message::Worker(g, ev) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!();
        };
        session.on_worker(g, ev);
        assert!(!session.has_checkpoint_in_flight());
        let Reply::Branch(state) = session
            .request(
                Request::Branch {
                    action: BranchRequest::ListCheckpoints,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(state.checkpoints.len(), 1);
        session.advance();
        assert_eq!(session.active.as_deref(), Some(r2.id.as_str()));
    }

    #[test]
    fn unrelated_worker_404_does_not_delete_valid_colab_checkpoint() {
        use crate::branches::{BranchRequest, CheckpointInfo};

        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("colab_404.tb");
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
        session.backend = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/live-rt".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: Some("stale-kernel-id".into()),
        };
        session.init_family().unwrap();

        let branch_dir = dir.path().join("branches");
        let mut family_path = None;
        for entry in fs::read_dir(&branch_dir).unwrap() {
            let proj = entry.unwrap().path();
            if proj.is_dir() {
                for fam in fs::read_dir(&proj).unwrap() {
                    let candidate = fam.unwrap().path().join("family.json");
                    if candidate.is_file() {
                        family_path = Some(candidate);
                    }
                }
            }
        }
        let family_path = family_path.unwrap();
        let mut raw_family: Value =
            serde_json::from_slice(&fs::read(&family_path).unwrap()).unwrap();
        let branch_id = raw_family["nodes"][0]["info"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let cp_id = "33333333333333333333333333333333";
        let frozen_path = family_path.parent().unwrap().join(format!("{cp_id}.tb"));
        let mut nb = session.notebook.clone();
        let ctx_hash = storage::write_notebook(&frozen_path, &mut nb).unwrap();
        raw_family["points"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "info": CheckpointInfo {
                    id: cp_id.into(),
                    branch: branch_id,
                    cell: "c1".into(),
                    run: "r1".into(),
                    created_ms: 1,
                    names: vec!["x".into()],
                    size_bytes: 2048,
                    pinned: false,
                    available: true,
                    location: "Colab · T4".into(),
                    downloaded: false,
                    colab: true,
                },
                "manifest": "f".repeat(64),
                "context_hash": ctx_hash,
                "parent_hash": "a".repeat(64),
                "backend": {
                    "kind": "colab",
                    "runtime_name": "runtimes/live-rt",
                    "variant": "VARIANT_GPU",
                    "accelerator": "T4",
                    "shape": "SHAPE_STANDARD",
                    "label": "Colab · T4"
                },
                "python": "/usr/bin/python3",
                "pending_op": {
                    "kind": "deleting",
                    "session": session.config.id.clone()
                }
            }));
        storage::write_json(&family_path, &raw_family).unwrap();

        // Worker launch failed with Jupyter kernel HTTP 404, while probe confirms live-rt EXISTS!
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        let expected_gen = session.worker_generation;
        let expected_backend = session.backend.clone();
        session.finish_checkpoint_worker_reconnect(
            branches::PendingReconnectCheckpoint::Delete {
                checkpoint_id: cp_id.into(),
                runtime_name: "runtimes/live-rt".into(),
                manifest: "f".repeat(64),
                py_hint: None,
                was_unresolved: false,
                op_id: None,
            },
            expected_gen,
            expected_backend.clone(),
            Instant::now() + CHECKPOINT_OP_TIMEOUT,
            branches::ReconnectWorkerOutcome::LaunchFailed(anyhow::anyhow!(
                "Jupyter proxy HTTP 404 Not Found: kernel missing"
            )),
            Some(crate::colab::RuntimeProbe::Found(
                crate::colab::ColabRuntime {
                    name: "runtimes/live-rt".into(),
                    ..Default::default()
                },
            )),
            resp_tx,
        );
        assert!(matches!(resp_rx.recv().unwrap(), Reply::Error { .. }));
        // Checkpoint and frozen notebook MUST STILL EXIST!
        assert!(frozen_path.exists());
        let Reply::Branch(state) = session
            .request(
                Request::Branch {
                    action: BranchRequest::ListCheckpoints,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(state.checkpoints.len(), 1);

        // Now probe explicitly confirms the runtime is gone -> local checkpoint IS removed!
        let (resp_tx2, resp_rx2) = mpsc::sync_channel(1);
        session.finish_checkpoint_worker_reconnect(
            branches::PendingReconnectCheckpoint::Delete {
                checkpoint_id: cp_id.into(),
                runtime_name: "runtimes/live-rt".into(),
                manifest: "f".repeat(64),
                py_hint: None,
                was_unresolved: false,
                op_id: None,
            },
            expected_gen,
            expected_backend,
            Instant::now() + CHECKPOINT_OP_TIMEOUT,
            branches::ReconnectWorkerOutcome::LaunchFailed(anyhow::anyhow!("worker failed")),
            Some(crate::colab::RuntimeProbe::ConfirmedNotFound),
            resp_tx2,
        );
        let Reply::Branch(after) = resp_rx2.recv().unwrap() else {
            panic!("expected Branch reply on confirmed missing runtime");
        };
        assert!(after.checkpoints.is_empty());
        assert!(!frozen_path.exists());
    }

    #[test]
    fn review_capacity_rejects_new_requests_without_evicting_idempotency_or_active_data_receipts() {
        use crate::guided::{Action, Candidate, Mode, Policy, Submission};

        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("reviews_cap.tb");
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);

        // 1. Create an approved active data receipt in open turn "data-turn".
        let data_sub = Submission {
            turn: "data-turn".into(),
            request_id: "data-req-0".into(),
            policy: Policy {
                mode: Mode::Explore,
                explore_turbo: true,
                live_turbo: false,
            },
            anchor: None,
            action: Action::Preview { name: "df".into() },
        };
        let Reply::Review(data_review) = session
            .request(Request::SubmitReview { item: data_sub }, "agent:data")
            .unwrap()
        else {
            panic!();
        };
        session.finish_review_data(
            &data_review.id,
            Reply::Exploration(serde_json::json!({"value": "important_table"})),
        );

        // 2. Fill the remaining 1,023 capacity slots with Live Turbo reviews across closed turns.
        let mut first_live_id = String::new();
        for i in 0..1023usize {
            let turn = format!("cap-turn-{}", i / 10);
            let sub = Submission {
                turn: turn.clone(),
                request_id: format!("cap-req-{i}"),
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
                        source: format!("k = {i}"),
                    }],
                    run: false,
                },
            };
            let Reply::Review(review) = session
                .request(Request::SubmitReview { item: sub }, "agent:cap")
                .unwrap()
            else {
                panic!();
            };
            if i == 0 {
                first_live_id = review.id;
            }
            if i % 10 == 9 || i == 1022 {
                session
                    .request(
                        Request::EndAgentTurn {
                            turn,
                            cancel: false,
                        },
                        "agent:cap",
                    )
                    .unwrap();
            }
        }
        let cells_before = session.notebook.cells.len();

        // 3. The 1,025th distinct submission MUST be rejected instead of evicting earlier records!
        let overflow_err = session
            .request(
                Request::SubmitReview {
                    item: Submission {
                        turn: "cap-turn-overflow".into(),
                        request_id: "overflow-req".into(),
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
                                source: "overflow = 1".into(),
                            }],
                            run: false,
                        },
                    },
                },
                "agent:cap",
            )
            .unwrap_err();
        assert!(
            overflow_err
                .message
                .contains("Too many recent review requests")
        );
        assert_eq!(session.notebook.cells.len(), cells_before);

        // 4. Replaying the VERY FIRST request (cap-req-0) MUST still hit compact idempotency
        //    and NOT duplicate the cell!
        let Reply::Review(replayed) = session
            .request(
                Request::SubmitReview {
                    item: Submission {
                        turn: "cap-turn-0".into(),
                        request_id: "cap-req-0".into(),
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
                                source: "k = 0".into(),
                            }],
                            run: false,
                        },
                    },
                },
                "agent:cap",
            )
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(replayed.id, first_live_id);
        assert_eq!(session.notebook.cells.len(), cells_before);

        // 5. Active unread data receipt in "data-turn" MUST NOT have been evicted!
        let Reply::Exploration(val) = session
            .request(Request::ReviewedData { id: data_review.id }, "agent:data")
            .unwrap()
        else {
            panic!("expected preserved active data receipt");
        };
        assert_eq!(val["value"], "important_table");
    }

    #[test]
    fn failed_recovery_discard_preserves_unknown_runs_for_subsequent_restore() {
        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("fail_discard.tb");
        let mut nb = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        let hash = storage::write_notebook(&nb_path, &mut nb).unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);
        session.file_hash = Some(hash.clone());
        // Put a directory at recovery_path so `fs::remove_file` inside `journal.clear` fails!
        let blocked_recovery_dir = dir.path().join("blocked_recovery_entry");
        fs::create_dir_all(&blocked_recovery_dir).unwrap();
        session.recovery_path = blocked_recovery_dir.clone();
        session.unknown_runs = vec!["unknown-run-preserve".into()];
        session.recovery = Some(Recovery {
            path: Some(nb_path),
            base_hash: Some(hash),
            next_hash: None,
            notebook: session.notebook.clone(),
            edits: Vec::new(),
            revisions: session.revisions.clone(),
            drafts: Vec::new(),
            active: None,
            unknown_runs: vec!["unknown-run-preserve".into()],
        });

        // Failed discard MUST NOT erase unknown_runs or drop recovery.
        assert!(
            session
                .request(Request::Recover { restore: false }, "cli")
                .is_err()
        );
        assert_eq!(
            session.unknown_runs,
            vec!["unknown-run-preserve".to_owned()]
        );
        assert!(session.recovery.is_some());

        // Subsequent restore after replacing recovery_path with a writable path preserves unknown_runs.
        fs::remove_dir_all(&blocked_recovery_dir).unwrap();
        session
            .request(Request::Recover { restore: true }, "cli")
            .unwrap();
        assert_eq!(
            session.unknown_runs,
            vec!["unknown-run-preserve".to_owned()]
        );
    }

    #[test]
    fn schema_error_and_empty_response_preserve_last_good_cached_schema() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);
        session.schema_cache_dir = Some(dir.path().join("schemas"));
        session.worker_generation = 1;
        let python = client::resolve_python(None, dir.path()).unwrap();
        let (wtx, _wrx) = mpsc::channel();
        session.worker = Some(Worker::start(&python, dir.path(), wtx).unwrap());

        // Seed a good cached schema on disk.
        let good = crate::connections::SchemaCache::new(
            "local",
            vec![crate::connections::TableSchema {
                name: "orders".into(),
                columns: vec![crate::connections::ColumnSchema {
                    name: "id".into(),
                    dtype: "INTEGER".into(),
                }],
            }],
        );
        session.save_schema_cache(&good);

        // 1. Truncation / introspection error returns Error AND preserves cached schema.
        let (err_tx, err_rx) = mpsc::sync_channel(1);
        session.pending_worker_rpcs.insert(
            "req-trunc".into(),
            PendingWorkerRpc {
                kind: WorkerRpcKind::IntrospectSchema {
                    connection: "local".into(),
                },
                recipient: WorkerRpcRecipient::Client(err_tx),
                deadline: Instant::now() + Duration::from_secs(10),
            },
        );
        session.on_worker(
            1,
            WorkerEvent::Schema {
                request_id: "req-trunc".into(),
                tables: Vec::new(),
                error: Some("schema response truncated past 1 MiB".into()),
            },
        );
        assert!(matches!(err_rx.recv().unwrap(), Reply::Error { .. }));
        assert_eq!(
            session.load_schema_cache("local").unwrap(),
            Some(good.clone())
        );

        // 2. Empty table response also preserves last good cached schema on disk.
        let (empty_tx, empty_rx) = mpsc::sync_channel(1);
        session.pending_worker_rpcs.insert(
            "req-empty".into(),
            PendingWorkerRpc {
                kind: WorkerRpcKind::IntrospectSchema {
                    connection: "local".into(),
                },
                recipient: WorkerRpcRecipient::Client(empty_tx),
                deadline: Instant::now() + Duration::from_secs(10),
            },
        );
        session.on_worker(
            1,
            WorkerEvent::Schema {
                request_id: "req-empty".into(),
                tables: Vec::new(),
                error: None,
            },
        );
        let Reply::Schema(empty_reply) = empty_rx.recv().unwrap() else {
            panic!("expected Schema reply");
        };
        assert!(empty_reply.tables.is_empty());
        assert_eq!(session.load_schema_cache("local").unwrap(), Some(good));
    }

    #[test]
    fn switch_backend_colab_existing_rejects_invalid_runtime_name() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);

        for bad in [
            "../other",
            "runtimes/../other",
            "runtimes/abc?foo=bar",
            "runtimes/abc#frag",
            "runtimes/a/b",
        ] {
            let target = crate::colab::KernelTarget::ColabExisting {
                runtime_name: bad.into(),
            };
            let (resp_tx, resp_rx) = mpsc::sync_channel(1);
            assert!(
                session
                    .try_defer_async_request(
                        &Request::SwitchBackend {
                            target: target.clone(),
                        },
                        "cli",
                        resp_tx,
                        None,
                    )
                    .is_none(),
                "expected invalid runtime_name {bad:?} to be rejected synchronously"
            );
            assert!(
                matches!(resp_rx.recv().unwrap(), Reply::Error { ref code, .. } if code == "invalid"),
                "expected invalid fault for {bad:?}"
            );
            assert!(!session.switch_backend_in_flight);

            let err = session.switch_backend(target, "cli").unwrap_err();
            assert_eq!(err.code, "invalid");
        }
    }

    #[test]
    fn marked_checkpoint_capture_protects_run_from_512_cancellations_and_publishes_failure_without_panic()
     {
        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());
        let Reply::Cell(cell) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "x = 1".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        let run = session.enqueue(
            Some(cell.id.clone()),
            Some(cell.revision),
            cell.source.clone(),
            "cli",
        );
        session.pending.clear();
        session.runs.get_mut(&run.id).unwrap().started = true;
        session.runs.get_mut(&run.id).unwrap().outcome = Some(Outcome::Succeeded);

        // Register a pending marked-checkpoint capture referencing `run.id`.
        let pending_capture = branches::PendingCapture {
            checkpoint_id: new_id(),
            cell: cell.id.clone(),
            run: run.id.clone(),
            names: vec!["x".into()],
            frozen_cells: session.notebook.cells.clone(),
            parent_hash: "0".repeat(64),
            backend: crate::colab::KernelBackend::Local,
            review: None,
        };
        session.pending_worker_rpcs.insert(
            "marked-req-1".into(),
            PendingWorkerRpc {
                kind: WorkerRpcKind::CheckpointCapture(Box::new(pending_capture)),
                recipient: WorkerRpcRecipient::MarkedCapture {
                    run_id: run.id.clone(),
                    actor: Actor {
                        id: "cli".into(),
                        kind: ActorKind::Cli,
                    },
                    cell: cell.id.clone(),
                },
                deadline: Instant::now() + Duration::from_secs(60),
            },
        );

        // Enqueue and cancel 520 subsequent runs so `prune_runs` evicts older completed runs.
        for i in 0..520 {
            let extra = session.enqueue(None, None, format!("y = {i}"), "cli");
            session.cancel(&extra.id, "cli").unwrap();
        }
        assert!(
            session.runs.contains_key(&run.id),
            "run referenced by pending marked-checkpoint capture must be protected from prune_runs"
        );

        // Failing the marked checkpoint publishes `checkpoint_failed` without panicking.
        let pending = session.pending_worker_rpcs.remove("marked-req-1").unwrap();
        session.send_empty_worker_rpc(Some("marked-req-1"), pending, true);
        assert!(
            session
                .events
                .iter()
                .any(|e| e.event.kind == "checkpoint_failed"
                    && e.event.run.as_deref() == Some(run.id.as_str()))
        );

        // Defense-in-depth: even if the run were completely absent from `session.runs`,
        // publishing MarkedCapture failure using captured metadata must NEVER panic.
        session.runs.remove(&run.id);
        session.run_actor_kinds.remove(&run.id);
        let pending_capture_2 = branches::PendingCapture {
            checkpoint_id: new_id(),
            cell: cell.id.clone(),
            run: run.id.clone(),
            names: vec!["x".into()],
            frozen_cells: session.notebook.cells.clone(),
            parent_hash: "0".repeat(64),
            backend: crate::colab::KernelBackend::Local,
            review: None,
        };
        let evicted_rpc = PendingWorkerRpc {
            kind: WorkerRpcKind::CheckpointCapture(Box::new(pending_capture_2)),
            recipient: WorkerRpcRecipient::MarkedCapture {
                run_id: run.id.clone(),
                actor: Actor {
                    id: "cli".into(),
                    kind: ActorKind::Cli,
                },
                cell: cell.id,
            },
            deadline: Instant::now() + Duration::from_secs(60),
        };
        session.send_empty_worker_rpc(Some("marked-req-2"), evicted_rpc, false);
        assert_eq!(
            session.events.back().map(|e| e.event.kind.as_str()),
            Some("checkpoint_failed")
        );
    }

    #[test]
    fn set_sql_meta_requires_sql_kind_and_matching_expected_revision() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());
        let Reply::Cell(code) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "x = 1".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        // Non-SQL cell MUST be rejected.
        let err = session
            .request(
                Request::SetSqlMeta {
                    id: code.id.clone(),
                    connection: Some("warehouse".into()),
                    into: None,
                    expected_revision: Some(code.revision),
                },
                "cli",
            )
            .unwrap_err();
        assert_eq!(err.code, "invalid");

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
            panic!();
        };
        // Wrong expected_revision MUST be rejected with CellChanged.
        let mismatch = session
            .request(
                Request::SetSqlMeta {
                    id: sql.id.clone(),
                    connection: Some("warehouse".into()),
                    into: None,
                    expected_revision: Some(sql.revision + 9),
                },
                "cli",
            )
            .unwrap_err();
        assert_eq!(mismatch.cause, Some(ErrorCause::CellChanged));

        // Matching expected_revision on SQL cell succeeds and bumps revision.
        let Reply::Cell(updated) = session
            .request(
                Request::SetSqlMeta {
                    id: sql.id.clone(),
                    connection: Some("warehouse".into()),
                    into: Some("df".into()),
                    expected_revision: Some(sql.revision),
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(updated.revision, sql.revision + 1);
        assert_eq!(updated.sql_connection.as_deref(), Some("warehouse"));
    }

    #[test]
    fn colab_checkpoint_reconnect_blocks_competing_rpcs_verifies_generation_and_restores_child_branch()
     {
        use crate::branches::BranchRequest;
        use crate::guided::ExploreOp;

        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("reconnect_parent.tb");
        let mut nb = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut nb).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/rt-reconn".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: None,
        };
        session.backend = colab_backend.clone();

        // 1. While reconnect is in flight, competing Variables / Explore / Complete / ensure_worker
        // MUST all be rejected!
        session.checkpoint_reconnect_in_flight = true;
        assert!(matches!(
            session.try_defer_worker_rpc(&Request::Variables, "cli", None),
            Some(Err(Fault {
                code: "conflict",
                ..
            }))
        ));
        assert!(matches!(
            session.try_defer_worker_rpc(
                &Request::Explore {
                    action: ExploreOp::InspectRuntime
                },
                "cli",
                None
            ),
            Some(Err(Fault {
                code: "conflict",
                ..
            }))
        ));
        assert!(matches!(
            session.try_defer_worker_rpc(
                &Request::Complete {
                    cell: session.notebook.cells[0].id.clone(),
                    line: 0,
                    col: 1,
                    source: None
                },
                "cli",
                None
            ),
            Some(Err(Fault {
                code: "conflict",
                ..
            }))
        ));
        assert!(session.ensure_worker().is_err());
        session.checkpoint_reconnect_in_flight = false;

        // 2. Stale worker_generation on finish_checkpoint_worker_reconnect rejects & drops worker!
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let (wtx, wrx) = mpsc::channel();
        let worker = Worker::start(&real_py, dir.path(), wtx).unwrap();
        session.worker_generation = 5;
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        session.finish_checkpoint_worker_reconnect(
            branches::PendingReconnectCheckpoint::Download {
                checkpoint_id: "cp-stale".into(),
                manifest: "a".repeat(64),
            },
            4, // stale expected_generation!
            colab_backend.clone(),
            Instant::now() + CHECKPOINT_OP_TIMEOUT,
            branches::ReconnectWorkerOutcome::Ready {
                worker: Box::new(worker),
                rx: wrx,
                restored: false,
            },
            None,
            resp_tx,
        );
        let Reply::Error { code, message, .. } = resp_rx.recv().unwrap() else {
            panic!("expected stale generation conflict");
        };
        assert_eq!(code, "conflict");
        assert!(message.contains("runtime changed"), "{message}");
        assert!(
            session.worker.is_none(),
            "stale reconnected worker must NOT be installed"
        );

        // 3. On a child branch, RestoreFailed records `available = false` and NEVER installs worker;
        // restored Ready worker restores saved inputs and records `available = true`!
        session.init_family().unwrap();
        let cp_id = "0123456789abcdef0123456789abcde0";
        let child_id = "0123456789abcdef0123456789abcde1";
        let child_dir = session.branch.dir_for_test().join(child_id);
        storage::private_dir(&child_dir).unwrap();
        let child_nb_path = child_dir.join("notebook.tb");
        let frozen_path = session.branch.dir_for_test().join(format!("{cp_id}.tb"));
        let mut frozen_nb = session.notebook.clone();
        let context_hash = storage::write_notebook(&frozen_path, &mut frozen_nb).unwrap();
        let mut child_nb = session.notebook.clone();
        child_nb.cells.push(StoredCell::new("y = x + 1".into()));
        storage::write_notebook(&child_nb_path, &mut child_nb).unwrap();

        let family_path = session.branch.dir_for_test().join("family.json");
        let mut raw_family: Value = storage::read_optional(&family_path).unwrap().unwrap();
        let root_branch_id = raw_family["nodes"][0]["info"]["id"].clone();
        raw_family["points"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "info": {
                    "id": cp_id,
                    "branch": root_branch_id,
                    "cell": session.notebook.cells[0].id,
                    "run": "run-parent",
                    "created_ms": 1,
                    "names": ["x"],
                    "size_bytes": 64,
                    "pinned": false,
                    "available": true,
                    "location": "Colab · T4",
                    "downloaded": false,
                    "colab": true
                },
                "manifest": "b".repeat(64),
                "context_hash": context_hash,
                "parent_hash": "c".repeat(64),
                "backend": colab_backend,
                "python": real_py
            }));
        raw_family["nodes"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "info": {
                    "id": child_id,
                    "name": "child",
                    "path": child_nb_path,
                    "parent": root_branch_id,
                    "checkpoint": cp_id,
                    "inherited": 1,
                    "session": null,
                    "available": true,
                    "last_run": null,
                    "compute": "Colab · T4"
                },
                "marks": {},
                "local_copy": null
            }));
        storage::write_json(&family_path, &raw_family).unwrap();

        let (ctx, _crx) = mpsc::channel();
        let mut child_session = dummy_session_with(dir.path(), Some(child_nb_path), ctx);
        assert!(child_session.branch.child());
        child_session.backend = colab_backend.clone();

        // RestoreFailed on child branch sets branch available=false and installs no worker.
        let (fail_tx, fail_rx) = mpsc::sync_channel(1);
        let child_gen = child_session.worker_generation;
        child_session.finish_checkpoint_worker_reconnect(
            branches::PendingReconnectCheckpoint::Download {
                checkpoint_id: cp_id.into(),
                manifest: "b".repeat(64),
            },
            child_gen,
            colab_backend.clone(),
            Instant::now() + CHECKPOINT_OP_TIMEOUT,
            branches::ReconnectWorkerOutcome::RestoreFailed {
                error: anyhow::anyhow!("restore failed on remote runtime"),
                worker: None,
            },
            None,
            fail_tx,
        );
        assert!(matches!(fail_rx.recv().unwrap(), Reply::Error { .. }));
        assert!(child_session.worker.is_none());
        let after_fail: Value = storage::read_optional(&family_path).unwrap().unwrap();
        assert_eq!(after_fail["nodes"][1]["info"]["available"], false);

        // Now reconnect with a mock worker that handles `checkpoint_restore` (and `checkpoint_download`)
        // when `restored == false` -> finish_checkpoint_worker_reconnect MUST call restore BEFORE installing!
        let restore_log = dir.path().join("restore_calls.log");
        let mock_worker_script = format!(
            r#"
import json, os, socket, sys

def send(sock, obj):
    sock.sendall((json.dumps(obj) + "\n").encode("utf-8"))

with socket.socket(fileno=int(sys.argv[1])) as sock:
    send(sock, {{"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}})
    with sock.makefile("rb") as ch:
        while line := ch.readline():
            msg = json.loads(line)
            cmd = msg.get("command")
            if cmd in ("checkpoint_restore", "checkpoint_download"):
                with open(r"{}", "a") as f:
                    f.write(cmd + "\n")
                send(sock, {{"event": "checkpoint", "request_id": msg["request_id"], "result": {{"checkpoint_id": msg["checkpoint_id"]}}}})
"#,
            restore_log.display()
        );
        let (wtx2, wrx2) = mpsc::channel();
        let mock_worker =
            Worker::start_with_script(&real_py, dir.path(), &mock_worker_script, wtx2).unwrap();
        let (ok_tx, _ok_rx) = mpsc::sync_channel(1);
        child_session.finish_checkpoint_worker_reconnect(
            branches::PendingReconnectCheckpoint::Download {
                checkpoint_id: cp_id.into(),
                manifest: "b".repeat(64),
            },
            child_gen,
            colab_backend,
            Instant::now() + CHECKPOINT_OP_TIMEOUT,
            branches::ReconnectWorkerOutcome::Ready {
                worker: Box::new(mock_worker),
                rx: wrx2,
                restored: false,
            },
            None,
            ok_tx,
        );
        assert!(
            child_session.worker.is_some(),
            "restored child worker should now be installed"
        );
        let logged_cmds = fs::read_to_string(&restore_log).unwrap_or_default();
        assert!(
            logged_cmds.contains("checkpoint_restore"),
            "child branch reconnect MUST restore saved branch inputs before installing: {logged_cmds}"
        );
        let after_ok: Value = storage::read_optional(&family_path).unwrap().unwrap();
        assert_eq!(after_ok["nodes"][1]["info"]["available"], true);
        let _ = child_session.request(
            Request::Branch {
                action: BranchRequest::ListCheckpoints,
            },
            "cli",
        );
    }

    #[test]
    fn timed_out_colab_switch_tracks_release_thread_for_shutdown_and_reports_release_failure_with_manual_instructions()
     {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/paid-fail-42".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: None,
        };

        // 1. Slow background release MUST NOT delay the timeout reply past the client deadline!
        // The timeout reply arrives IMMEDIATELY with `runtime_name`, `cleanup pending`, and
        // `turbobook colab stop <id>`, and once the slow release fails, the session records &
        // publishes `colab_cleanup_failed` preserving manual stop instructions!
        {
            let (tx, rx) = mpsc::channel();
            let mut session = dummy_session_with(dir.path(), None, tx);
            let (wtx, wrx) = mpsc::channel();
            let worker = Worker::start(&real_py, dir.path(), wtx).unwrap();
            let (gate_tx, gate_rx) = mpsc::channel::<()>();
            let alloc = crate::colab::OwnedColabAllocation::new_with_hook(
                "runtimes/paid-fail-42",
                move |_name| {
                    let _ = gate_rx.recv();
                    anyhow::bail!("Colab API 503 Unavailable");
                },
            );
            let (resp_tx, resp_rx) = mpsc::sync_channel(1);
            session.on_async(AsyncResult::BackendSwitched {
                actor: "cli".into(),
                deadline: Instant::now() - Duration::from_secs(1),
                result: Ok(PreparedBackendSwitch {
                    backend: colab_backend.clone(),
                    worker,
                    rx: wrx,
                    allocation: Some(alloc),
                    discovered_python: None,
                }),
                deferred_cleanup: None,
                respond: resp_tx,
            });
            // Reply MUST arrive immediately EVEN WHILE background release is still blocked on gate!
            let Reply::Error { message, .. } =
                resp_rx.recv_timeout(Duration::from_millis(200)).unwrap()
            else {
                panic!("expected immediate timeout error reply");
            };
            assert!(
                !message.contains("confirmed deletion"),
                "pending cleanup must never claim deletion succeeded: {message}"
            );
            assert!(
                message.contains("cleanup pending")
                    && message.contains("runtimes/paid-fail-42")
                    && message.contains("turbobook colab stop runtimes/paid-fail-42"),
                "immediate timeout reply must preserve runtime ID, cleanup pending, and stop command: {message}"
            );
            assert_eq!(session.background_release_tasks.len(), 1);

            // Now let the slow release finish with 503 failure -> session records & emits failure.
            gate_tx.send(()).unwrap();
            let Message::Async(res) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
                panic!("expected ColabReleaseFinished async message");
            };
            session.on_async(*res);
            let recorded = session
                .last_colab_cleanup
                .as_deref()
                .expect("recorded final cleanup status");
            assert!(
                recorded.contains("runtimes/paid-fail-42")
                    && recorded.contains("turbobook colab stop runtimes/paid-fail-42")
                    && recorded.contains("503"),
                "failed release notice must preserve runtime ID and manual stop command: {recorded}"
            );
            assert!(
                session
                    .events
                    .iter()
                    .any(|e| e.event.kind == "colab_cleanup_failed"),
                "expected colab_cleanup_failed event"
            );
            session.join_background_tasks();
        }

        // 2. Shutdown (`join_background_tasks`) MUST wait for an active background release thread!
        {
            let (tx, _rx) = mpsc::channel();
            let mut session = dummy_session_with(dir.path(), None, tx);
            let (wtx, wrx) = mpsc::channel();
            let worker = Worker::start(&real_py, dir.path(), wtx).unwrap();
            let completed = Arc::new(AtomicBool::new(false));
            let completed_hook = completed.clone();
            let alloc = crate::colab::OwnedColabAllocation::new_with_hook(
                "runtimes/paid-slow-shutdown",
                move |name| {
                    thread::sleep(Duration::from_millis(120));
                    completed_hook.store(true, Ordering::SeqCst);
                    Ok(name.to_owned())
                },
            );
            let (resp_tx, _resp_rx) = mpsc::sync_channel(1);
            session.on_async(AsyncResult::BackendSwitched {
                actor: "cli".into(),
                deadline: Instant::now() - Duration::from_secs(1),
                result: Ok(PreparedBackendSwitch {
                    backend: colab_backend,
                    worker,
                    rx: wrx,
                    allocation: Some(alloc),
                    discovered_python: None,
                }),
                deferred_cleanup: None,
                respond: resp_tx,
            });
            assert!(!completed.load(Ordering::SeqCst));
            session.join_background_tasks();
            assert!(
                completed.load(Ordering::SeqCst),
                "shutdown must join active release threads before exit"
            );
        }
    }

    #[test]
    fn legacy_unnumbered_stdin_reply_accepted_on_prompt_1_and_rejected_on_prompt_2() {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);
        let (wtx, _wrx) = mpsc::channel();
        let worker = Worker::start(&real_py, dir.path(), wtx).unwrap();
        session.worker_generation = 1;
        session.install_worker(worker);

        let run = session.enqueue(None, None, "input()".into(), "cli");
        session.pending.clear();
        session.active = Some(run.id.clone());

        // Prompt 1 (sequence == 1): legacy unnumbered reply (sequence: None) is accepted.
        session.on_worker(
            1,
            WorkerEvent::StdinRequest {
                run: run.id.clone(),
                prompt: "First: ".into(),
                password: false,
            },
        );
        assert_eq!(session.stdin_prompt.as_ref().unwrap().sequence, 1);
        session
            .request(
                Request::StdinReply {
                    run: run.id.clone(),
                    text: "ans1".into(),
                    sequence: None,
                },
                "cli",
            )
            .unwrap();
        assert!(session.stdin_prompt.is_none());

        // Prompt 2 (sequence == 2): delayed legacy unnumbered reply MUST be REJECTED!
        session.on_worker(
            1,
            WorkerEvent::StdinRequest {
                run: run.id.clone(),
                prompt: "Second: ".into(),
                password: false,
            },
        );
        assert_eq!(session.stdin_prompt.as_ref().unwrap().sequence, 2);
        let rejected = session
            .request(
                Request::StdinReply {
                    run: run.id.clone(),
                    text: "stale-unnumbered".into(),
                    sequence: None,
                },
                "cli",
            )
            .unwrap_err();
        assert_eq!(rejected.code, "conflict");
        // Prompt 2 must remain active until answered with sequence: Some(2)!
        assert_eq!(session.stdin_prompt.as_ref().unwrap().sequence, 2);
        session
            .request(
                Request::StdinReply {
                    run: run.id,
                    text: "ans2".into(),
                    sequence: Some(2),
                },
                "cli",
            )
            .unwrap();
        assert!(session.stdin_prompt.is_none());
    }

    #[test]
    fn structural_undo_and_reedit_preserve_strictly_monotonic_cell_revisions() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());
        let Reply::Cell(c1) = session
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
            panic!();
        };
        let mut seen = HashSet::from([c1.revision]);
        assert_eq!(c1.revision, 1);

        // Edit -> rev 2
        let Reply::Cell(edited) = session
            .request(
                Request::Edit {
                    cell: c1.id.clone(),
                    revision: 1,
                    source: "a = 10\nb = 20".into(),
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(edited.revision, 2);
        assert!(seen.insert(edited.revision));

        // Split -> c1 rev becomes 3
        session
            .request(
                Request::SplitCell {
                    id: c1.id.clone(),
                    offset: 6,
                    expected_revision: Some(2),
                },
                "cli",
            )
            .unwrap();
        let rev_after_split = session.revisions[&c1.id];
        assert_eq!(rev_after_split, 3);
        assert!(seen.insert(rev_after_split));

        // Structural Undo of Split -> MUST NOT regress c1 back to 2 (must advance to 4)!
        session.request(Request::UndoStructure, "cli").unwrap();
        let rev_after_undo = session.revisions[&c1.id];
        assert!(
            rev_after_undo > rev_after_split,
            "undo must strictly advance revision: got {rev_after_undo} vs {rev_after_split}"
        );
        assert!(seen.insert(rev_after_undo));

        // Re-edit after undo -> MUST advance to 5 (never reusing 2 or 3)!
        let Reply::Cell(reedited) = session
            .request(
                Request::Edit {
                    cell: c1.id.clone(),
                    revision: rev_after_undo,
                    source: "a = 999".into(),
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        assert!(reedited.revision > rev_after_undo);
        assert!(seen.insert(reedited.revision));
    }

    #[test]
    fn drive_pull_defeats_aba_remove_restore_rejects_u64_max_and_skips_bump_on_output_only_change()
    {
        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("pull_revs.tb");
        let mut c1 = StoredCell::new("x = 1".into());
        c1.id = "cell-aba-1".into();
        c1.set_source_revision(2);
        c1.record_result(
            2,
            &Actor {
                id: "cli".into(),
                kind: ActorKind::Cli,
            },
        );
        let mut initial = Notebook {
            cells: vec![c1],
            ..Notebook::default()
        };
        let sha = storage::write_notebook(&nb_path, &mut initial).unwrap();
        crate::drive::save_manifest(
            &nb_path,
            &crate::drive::DriveSyncManifest {
                file_id: "1AbaPullTest123".into(),
                name: "pull_revs.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-1".into()),
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: Some(sha),
                conflict: false,
                conflict_message: None,
            },
        )
        .unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);

        // 1. Output-only Drive pull (same source/kind/SQL meta, new outputs & exec_count):
        // MUST NOT bump `source_revision` (prevents false "Earlier code" badge!).
        let mut out_only = StoredCell::new("x = 1".into());
        out_only.id = "cell-aba-1".into();
        out_only.set_source_revision(2);
        out_only.outputs.push(Output {
            kind: "stdout".into(),
            text: Some("remote output\n".into()),
            ..Default::default()
        });
        out_only.meta.insert("exec_count".into(), Value::from(9));
        let staged_out = crate::drive::test_stage_drive_pull(
            &nb_path,
            &Notebook {
                cells: vec![out_only],
                ..Notebook::default()
            },
            "rev-2",
        )
        .unwrap();
        let (rtx, rrx) = mpsc::sync_channel(1);
        session.drive_sync_in_flight = true;
        session.on_async(AsyncResult::DrivePull {
            actor: "cli".into(),
            path: nb_path.clone(),
            discard_local: false,
            expected_revision: session.revision,
            expected_file_hash: session.file_hash.clone(),
            expected_draft_generation: session.draft_generation,
            result: Ok(staged_out),
            respond: rtx,
        });
        assert!(matches!(rrx.recv().unwrap(), Reply::DriveSynced(_)));
        assert_eq!(
            session.revisions["cell-aba-1"], 2,
            "output-only Drive pull must NOT bump source_revision"
        );

        // 2. ABA remove + restore: delete `cell-aba-1` locally & save, then Drive pull restores
        // `cell-aba-1` with incoming rev 1 -> MUST bump past historical high-water mark (2 -> 3)!
        session
            .request(
                Request::Delete {
                    cell: "cell-aba-1".into(),
                    revision: 2,
                },
                "cli",
            )
            .unwrap();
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
        assert!(!session.revisions.contains_key("cell-aba-1"));
        assert_eq!(session.highest_cell_revisions["cell-aba-1"], 2);

        let mut restored = StoredCell::new("x = 'restored'".into());
        restored.id = "cell-aba-1".into();
        restored.set_source_revision(1);
        let staged_aba = crate::drive::test_stage_drive_pull(
            &nb_path,
            &Notebook {
                cells: vec![restored],
                ..Notebook::default()
            },
            "rev-3",
        )
        .unwrap();
        let (rtx2, rrx2) = mpsc::sync_channel(1);
        session.drive_sync_in_flight = true;
        session.on_async(AsyncResult::DrivePull {
            actor: "cli".into(),
            path: nb_path.clone(),
            discard_local: true,
            expected_revision: session.revision,
            expected_file_hash: session.file_hash.clone(),
            expected_draft_generation: session.draft_generation,
            result: Ok(staged_aba),
            respond: rtx2,
        });
        assert!(matches!(rrx2.recv().unwrap(), Reply::DriveSynced(_)));
        assert_eq!(
            session.revisions["cell-aba-1"], 3,
            "remove+restore must bump past deleted cell's highest revision (defeating ABA)"
        );

        // 3. u64::MAX overflow MUST be rejected cleanly BEFORE replacing disk!
        let before_disk = fs::read(&nb_path).unwrap();
        session.revisions.insert("cell-aba-1".into(), u64::MAX);
        session
            .highest_cell_revisions
            .insert("cell-aba-1".into(), u64::MAX);
        let mut overflow_cell = StoredCell::new("x = 'overflow'".into());
        overflow_cell.id = "cell-aba-1".into();
        overflow_cell.set_source_revision(1);
        let staged_overflow = crate::drive::test_stage_drive_pull(
            &nb_path,
            &Notebook {
                cells: vec![overflow_cell],
                ..Notebook::default()
            },
            "rev-4",
        )
        .unwrap();
        let (rtx3, rrx3) = mpsc::sync_channel(1);
        session.drive_sync_in_flight = true;
        session.on_async(AsyncResult::DrivePull {
            actor: "cli".into(),
            path: nb_path.clone(),
            discard_local: true,
            expected_revision: session.revision,
            expected_file_hash: session.file_hash.clone(),
            expected_draft_generation: session.draft_generation,
            result: Ok(staged_overflow),
            respond: rtx3,
        });
        let Reply::Error { code, message, .. } = rrx3.recv().unwrap() else {
            panic!("expected overflow rejection");
        };
        assert_eq!(code, "conflict");
        assert!(message.contains("u64::MAX"), "{message}");
        assert_eq!(
            fs::read(&nb_path).unwrap(),
            before_disk,
            "disk notebook must remain untouched when revision bump overflows u64::MAX"
        );
    }

    #[test]
    fn drive_pull_discard_local_rejects_stale_expected_revision_and_draft_generation_before_download()
     {
        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("confirm_race.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
        session
            .request(
                Request::AttachAs {
                    kind: ActorKind::Mac,
                },
                "ed-a",
            )
            .unwrap();
        session
            .request(
                Request::AttachAs {
                    kind: ActorKind::Mac,
                },
                "ed-b",
            )
            .unwrap();

        // Editor A opens confirmation dialog and captures Snapshot (revision + draft_generation).
        let snap_before = session.snapshot();
        assert_eq!(snap_before.draft_generation, 0);

        // Editor B submits a new draft while Editor A's confirmation dialog is open!
        let cell_id = session.notebook.cells[0].id.clone();
        session
            .request(
                Request::Draft {
                    draft: Some(Draft {
                        cell: Some(cell_id),
                        base_revision: Some(1),
                        base: "x = 1".into(),
                        source: "x = 'editor-b-new-draft'".into(),
                    }),
                },
                "ed-b",
            )
            .unwrap();
        let snap_after = session.snapshot();
        assert_eq!(snap_after.draft_generation, 1);

        // Editor A confirms discard_local pull with stale expected_draft_generation -> rejected
        // BEFORE starting download, preserving Editor B's draft!
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        assert!(
            session
                .try_defer_async_request(
                    &Request::DriveSync {
                        force: false,
                        pull: true,
                        discard_local: true,
                        expected_revision: Some(snap_before.revision),
                        expected_draft_generation: Some(snap_before.draft_generation),
                        expected_file_id: None,
                        operation_id: None,
                    },
                    "ed-a",
                    resp_tx,
                    None,
                )
                .is_none()
        );
        let Reply::Error { code, message, .. } = resp_rx.recv().unwrap() else {
            panic!("expected conflict");
        };
        assert_eq!(code, "conflict");
        assert!(message.contains("drafts changed"), "{message}");
        assert!(!session.drive_sync_in_flight);
        assert_eq!(
            session.drafts.get("ed-b").map(|d| d.source.as_str()),
            Some("x = 'editor-b-new-draft'")
        );

        // Stale expected_revision is also rejected with NotebookChanged BEFORE download!
        let (resp_tx2, resp_rx2) = mpsc::sync_channel(1);
        assert!(
            session
                .try_defer_async_request(
                    &Request::DriveSync {
                        force: false,
                        pull: true,
                        discard_local: true,
                        expected_revision: Some(snap_after.revision + 99),
                        expected_draft_generation: Some(snap_after.draft_generation),
                        expected_file_id: None,
                        operation_id: None,
                    },
                    "ed-a",
                    resp_tx2,
                    None,
                )
                .is_none()
        );
        let Reply::Error { cause, .. } = resp_rx2.recv().unwrap() else {
            panic!("expected NotebookChanged");
        };
        assert_eq!(cause, Some(ErrorCause::NotebookChanged));
        assert!(!session.drive_sync_in_flight);

        // Even with fresh expected_revision & expected_draft_generation, Editor A cannot
        // discard Editor B's pre-existing active draft (and SessionState mirrors draft_generation).
        assert_eq!(
            session.state().draft_generation,
            snap_after.draft_generation
        );
        let (resp_tx3, resp_rx3) = mpsc::sync_channel(1);
        assert!(
            session
                .try_defer_async_request(
                    &Request::DriveSync {
                        force: false,
                        pull: true,
                        discard_local: true,
                        expected_revision: Some(snap_after.revision),
                        expected_draft_generation: Some(snap_after.draft_generation),
                        expected_file_id: None,
                        operation_id: None,
                    },
                    "ed-a",
                    resp_tx3,
                    None,
                )
                .is_none()
        );
        let Reply::Error { code, message, .. } = resp_rx3.recv().unwrap() else {
            panic!("expected conflict preserving Editor B's draft");
        };
        assert_eq!(code, "conflict");
        assert!(message.contains("another editor"), "{message}");
        assert!(!session.drive_sync_in_flight);
        assert_eq!(
            session.drafts.get("ed-b").map(|d| d.source.as_str()),
            Some("x = 'editor-b-new-draft'")
        );
    }

    #[test]
    fn get_run_state_returns_metadata_without_outputs_and_not_found_cause_when_evicted() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());
        let run = session.enqueue(None, None, "print('hi')".into(), "cli");
        session.pending.clear();
        session.runs.get_mut(&run.id).unwrap().started = true;
        session.runs.get_mut(&run.id).unwrap().outputs.push(Output {
            kind: "stdout".into(),
            text: Some("x".repeat(1024)),
            ..Default::default()
        });
        session.runs.get_mut(&run.id).unwrap().outcome = Some(Outcome::Succeeded);

        let Reply::RunState { run: status, pause } = session
            .request(Request::GetRunState { id: run.id.clone() }, "cli")
            .unwrap()
        else {
            panic!("expected RunState");
        };
        assert_eq!(status.id, run.id);
        assert_eq!(status.outcome, Some(Outcome::Succeeded));
        assert_eq!(status.outputs.count, 1);
        assert!(pause.is_none());

        // Missing or evicted run ID returns code="not_found" with ErrorCause::NotFound!
        session.runs.remove(&run.id);
        let err = session
            .request(Request::GetRunState { id: run.id }, "cli")
            .unwrap_err();
        assert_eq!(err.code, "not_found");
        assert_eq!(err.cause, Some(ErrorCause::NotFound));
    }

    #[test]
    fn session_level_mutation_idempotency_survives_restart_disconnect_and_backend_switch_and_supports_get_review()
     {
        use crate::guided::{Action, Candidate, Decision, Mode, Policy, Submission};

        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());
        let actor = "agent:live@codex";
        let submission = Submission {
            turn: "turn-idem-1".into(),
            request_id: "req-idem-1".into(),
            policy: Policy {
                mode: Mode::Live,
                explore_turbo: false,
                live_turbo: true,
            },
            anchor: None,
            action: Action::Cells {
                cells: vec![Candidate {
                    kind: CellKind::Code,
                    source: "val = 42".into(),
                    cell: None,
                    revision: None,
                }],
                run: false,
            },
        };

        // 1. Auto-approved Live Turbo mutation adds 1 cell.
        let Reply::Review(first) = session
            .request(
                Request::SubmitReview {
                    item: submission.clone(),
                },
                actor,
            )
            .unwrap()
        else {
            panic!("expected Review");
        };
        assert_eq!(first.decision, Some(Decision::Add));
        assert_eq!(session.notebook.cells.len(), 1);
        let added_cell_id = first.cells[0].0.clone();

        // Also seed a worker-dependent exploration owner and pending undecided review.
        session
            .guided
            .owners
            .insert(uuid::Uuid::new_v4().to_string(), actor.into());
        let Reply::Review(pending_rev) = session
            .request(
                Request::SubmitReview {
                    item: Submission {
                        turn: "turn-idem-1".into(),
                        request_id: "req-pending".into(),
                        policy: Policy {
                            mode: Mode::Live,
                            explore_turbo: false,
                            live_turbo: false,
                        },
                        anchor: None,
                        action: Action::Cells {
                            cells: vec![Candidate {
                                kind: CellKind::Code,
                                source: "pending = 1".into(),
                                cell: None,
                                revision: None,
                            }],
                            run: false,
                        },
                    },
                },
                actor,
            )
            .unwrap()
        else {
            panic!();
        };
        // GetReview works on pending review.
        let Reply::Review(got_pending) = session
            .request(
                Request::GetReview {
                    id: pending_rev.id.clone(),
                },
                actor,
            )
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(got_pending.id, pending_rev.id);
        assert_eq!(got_pending.decision, None);

        // 2. Restart kernel -> worker-dependent owners & pending reviews cleared,
        // BUT completed mutation idempotency and GetReview survive!
        session
            .request(Request::RestartKernel { python: None }, "cli")
            .unwrap();
        assert!(session.guided.owners.is_empty());
        assert!(session.guided.pending().is_empty());

        let Reply::Review(retried_after_restart) = session
            .request(
                Request::SubmitReview {
                    item: submission.clone(),
                },
                actor,
            )
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(retried_after_restart.id, first.id);
        assert_eq!(retried_after_restart.cells[0].0, added_cell_id);
        assert_eq!(
            session.notebook.cells.len(),
            1,
            "retried mutation after kernel restart must NOT insert a duplicate cell"
        );

        // Read-only GetReview returns the recorded outcome after kernel restart!
        let Reply::Review(got_completed) = session
            .request(
                Request::GetReview {
                    id: first.id.clone(),
                },
                actor,
            )
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(got_completed.id, first.id);
        assert_eq!(got_completed.decision, Some(Decision::Add));
        assert_eq!(got_completed.cells, first.cells);

        // 3. Worker disconnect & backend switch ALSO preserve completed mutation idempotency!
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let (wtx, _wrx) = mpsc::channel();
        let worker = Worker::start(&real_py, dir.path(), wtx).unwrap();
        session.worker_generation += 1;
        let worker_gen = session.worker_generation;
        session.install_worker(worker);
        session.on_worker(worker_gen, WorkerEvent::Disconnected("crash".into()));

        let Reply::Review(retried_after_disconnect) = session
            .request(
                Request::SubmitReview {
                    item: submission.clone(),
                },
                actor,
            )
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(retried_after_disconnect.id, first.id);
        assert_eq!(session.notebook.cells.len(), 1);

        session.finish_backend_switch(crate::colab::KernelBackend::Local, None, "cli");
        let Reply::Review(retried_after_switch) = session
            .request(Request::SubmitReview { item: submission }, actor)
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(retried_after_switch.id, first.id);
        assert_eq!(session.notebook.cells.len(), 1);

        // Unknown review ID returns ErrorCause::NotFound.
        let missing = session
            .request(
                Request::GetReview {
                    id: "nonexistent-review".into(),
                },
                actor,
            )
            .unwrap_err();
        assert_eq!(missing.code, "not_found");
        assert_eq!(missing.cause, Some(ErrorCause::NotFound));
    }

    #[test]
    fn ambiguous_catalog_sync_error_preserves_committed_checkpoint_and_download() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());
        let Reply::Cell(cell) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "x = 7".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        session.init_family().unwrap();
        let family_path = session.branch.dir_for_test().join("family.json");
        let cp_id = "abcdef0123456789abcdef0123456789";
        let data_dir = session.branch.dir_for_test().join("data").join(cp_id);
        fs::create_dir_all(&data_dir).unwrap();
        fs::write(data_dir.join("manifest.json"), b"{}").unwrap();
        let pending = branches::PendingCapture {
            checkpoint_id: cp_id.into(),
            cell: cell.id,
            run: "run-sync-fault".into(),
            names: vec!["x".into()],
            frozen_cells: session.notebook.cells.clone(),
            parent_hash: "a".repeat(64),
            backend: crate::colab::KernelBackend::Local,
            review: None,
        };

        // Inject a post-persist parent-dir sync fault on `family.json`!
        storage::inject_post_persist_sync_fault(family_path.clone());
        let reply = session.finish_async_capture(
            pending,
            serde_json::json!({
                "checkpoint_id": cp_id,
                "manifest_sha256": "b".repeat(64),
                "size_bytes": 16
            }),
            None,
            None,
        );
        assert!(matches!(reply, Reply::Error { .. }));

        // Because `family.json` WAS already persisted on disk before sync failed,
        // the frozen notebook AND checkpoint data MUST be preserved (NOT deleted)!
        assert!(
            session
                .branch
                .dir_for_test()
                .join(format!("{cp_id}.tb"))
                .is_file(),
            "committed checkpoint frozen notebook must not be deleted on post-persist sync error"
        );
        assert!(
            data_dir.join("manifest.json").is_file(),
            "committed checkpoint data must not be deleted on post-persist sync error"
        );
        let family: Value = storage::read_optional(&family_path).unwrap().unwrap();
        assert!(
            family["points"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["info"]["id"] == cp_id)
        );
    }

    #[test]
    fn expired_checkpoint_cleanup_reconciles_after_worker_exit_and_enforces_256_cap() {
        use crate::branches::BranchRequest;

        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());
        session.init_family().unwrap();
        let cp_id = "11111111111111111111111111111111";
        let orphan_dir = session.branch.dir_for_test().join("data").join(cp_id);
        fs::create_dir_all(&orphan_dir).unwrap();
        fs::write(orphan_dir.join("late.bin"), b"late").unwrap();

        // 1. Expired checkpoint from worker_generation=1 survives generation bump until reconciled
        // after old worker exits (or shutdown), and late replies for old generation are still handled!
        session.worker_generation = 2;
        session.expired_checkpoints.insert(
            "late-req-1".into(),
            ExpiredCheckpointOp::Capture {
                checkpoint_id: cp_id.into(),
                backend: crate::colab::KernelBackend::Local,
                runtime_name: None,
                worker_generation: 1,
                late_manifest_sha256: None,
            },
        );
        session.on_worker(
            1,
            WorkerEvent::Checkpoint {
                request_id: "late-req-1".into(),
                result: serde_json::json!({"checkpoint_id": cp_id}),
                error: None,
            },
        );
        assert!(
            !orphan_dir.exists(),
            "late checkpoint reply from old worker generation must still clean up orphan files"
        );
        assert!(session.expired_checkpoints.is_empty());

        // 2. Reaching the 256 cap REJECTS new captures (never silently dropping cleanup records!).
        for i in 0..MAX_EXPIRED_CHECKPOINTS {
            session.expired_checkpoints.insert(
                format!("cap-{i}"),
                ExpiredCheckpointOp::Download {
                    checkpoint_id: format!("{i:032x}"),
                    worker_generation: 2,
                    deadline: Instant::now() + CHECKPOINT_OP_TIMEOUT,
                },
            );
        }
        let err = session
            .start_deferred_branch_op(
                &BranchRequest::CreateCheckpoint {
                    names: vec!["x".into()],
                },
                "cli",
                Instant::now() + CHECKPOINT_OP_TIMEOUT,
            )
            .err()
            .expect("must reject new capture when expired tracking hits 256 cap");
        assert_eq!(err.code, "conflict");
        assert!(
            err.message.contains("Too many timed-out checkpoint"),
            "{}",
            err.message
        );
        assert_eq!(session.expired_checkpoints.len(), MAX_EXPIRED_CHECKPOINTS);
    }

    #[test]
    fn timed_out_remote_checkpoint_delete_blocks_pin_and_branch_until_confirmed_or_pruned() {
        use crate::branches::BranchRequest;

        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());
        let Reply::Cell(cell) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "x = 1".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        session.init_family().unwrap();
        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/del-timeout-rt".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: None,
        };
        session.backend = colab_backend.clone();

        let cp_id = "22222222222222222222222222222222";
        let frozen_path = session.branch.dir_for_test().join(format!("{cp_id}.tb"));
        let mut frozen = session.notebook.clone();
        let context_hash = storage::write_notebook(&frozen_path, &mut frozen).unwrap();
        let family_path = session.branch.dir_for_test().join("family.json");
        let mut raw_family: Value = storage::read_optional(&family_path).unwrap().unwrap();
        let root_branch_id = raw_family["nodes"][0]["info"]["id"].clone();
        raw_family["points"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "info": {
                    "id": cp_id,
                    "branch": root_branch_id,
                    "cell": cell.id,
                    "run": "run-del-timeout",
                    "created_ms": 1,
                    "names": ["x"],
                    "size_bytes": 128,
                    "pinned": false,
                    "available": true,
                    "location": "Colab · T4",
                    "downloaded": false,
                    "colab": true
                },
                "manifest": "d".repeat(64),
                "context_hash": context_hash,
                "parent_hash": "e".repeat(64),
                "backend": colab_backend,
                "python": "/usr/bin/python3",
                "pending_op": {
                    "kind": "deleting",
                    "session": session.config.id.clone()
                }
            }));
        storage::write_json(&family_path, &raw_family).unwrap();

        // Simulate a timed-out remote CheckpointDelete RPC.
        let (rtx, rrx) = mpsc::sync_channel(1);
        session.worker_generation = 1;
        session.pending_worker_rpcs.insert(
            "del-rpc-1".into(),
            PendingWorkerRpc {
                kind: WorkerRpcKind::CheckpointDelete {
                    checkpoint_id: cp_id.into(),
                },
                recipient: WorkerRpcRecipient::Client(rtx),
                deadline: Instant::now() - Duration::from_secs(1),
            },
        );
        assert!(session.expire_worker_rpcs());
        let Reply::Error { message, .. } = rrx.recv().unwrap() else {
            panic!("expected timeout error");
        };
        assert!(message.contains("unresolved deleting state"), "{message}");

        // While remote deletion outcome is unresolved, BOTH `PinCheckpoint` AND `CreateBranch`
        // MUST remain blocked!
        let pin_err = session
            .request(
                Request::Branch {
                    action: BranchRequest::PinCheckpoint {
                        checkpoint: cp_id.into(),
                        pinned: true,
                    },
                },
                "cli",
            )
            .unwrap_err();
        assert_eq!(pin_err.code, "conflict");
        assert!(
            pin_err.message.contains("being deleted"),
            "{}",
            pin_err.message
        );

        let branch_err = session
            .request(
                Request::Branch {
                    action: BranchRequest::CreateBranch {
                        checkpoint: cp_id.into(),
                        name: "forbidden-branch".into(),
                    },
                },
                "cli",
            )
            .unwrap_err();
        assert!(
            branch_err.message.contains("unavailable"),
            "{}",
            branch_err.message
        );

        // When the worker eventually confirms remote deletion succeeded, commit_delete finishes cleanly!
        session.on_worker(
            1,
            WorkerEvent::Checkpoint {
                request_id: "del-rpc-1".into(),
                result: serde_json::json!({"checkpoint_id": cp_id}),
                error: None,
            },
        );
        assert!(!frozen_path.exists());
        let Reply::Branch(state) = session
            .request(
                Request::Branch {
                    action: BranchRequest::ListCheckpoints,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        assert!(state.checkpoints.is_empty());
    }

    #[test]
    fn finish_backend_switch_commits_without_waiting_for_slow_old_worker_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);
        let (wtx, _wrx) = mpsc::channel();
        // Start a worker that ignores EOF briefly (simulating slow remote shutdown).
        let worker = Worker::start(&real_py, dir.path(), wtx).unwrap();
        session.worker_generation = 1;
        session.install_worker(worker);

        let start = Instant::now();
        let reply = session.finish_backend_switch(crate::colab::KernelBackend::Local, None, "cli");
        assert!(matches!(reply, Reply::Snapshot(_)));
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "backend switch commit should not block on old worker shutdown"
        );
        assert_eq!(session.background_release_tasks.len(), 1);
        session.join_background_tasks();
    }

    #[test]
    fn structural_undo_and_redo_advance_deleted_cell_revision_check_overflow_and_preserve_inherited_meta()
     {
        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());

        // Add cell c1, edit to rev 2, delete it, then undo delete -> must restore at rev 3 (NOT 2)!
        let Reply::Cell(c1) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "a = 1".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        let Reply::Cell(c1_v2) = session
            .request(
                Request::Edit {
                    cell: c1.id.clone(),
                    revision: 1,
                    source: "a = 2".into(),
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(c1_v2.revision, 2);

        // Delete at rev 2, then UndoStructure.
        session
            .request(
                Request::Delete {
                    cell: c1.id.clone(),
                    revision: 2,
                },
                "cli",
            )
            .unwrap();
        assert!(session.notebook.cells.is_empty());

        let Reply::Snapshot(after_undo) = session.request(Request::UndoStructure, "cli").unwrap()
        else {
            panic!();
        };
        assert_eq!(after_undo.cells.len(), 1);
        assert_eq!(after_undo.cells[0].id, c1.id);
        assert_eq!(after_undo.cells[0].revision, 3);

        // Stale Edit AND stale Run at revision 2 MUST BOTH be rejected!
        let stale_edit = session
            .request(
                Request::Edit {
                    cell: c1.id.clone(),
                    revision: 2,
                    source: "stale".into(),
                    run: None,
                },
                "stale-editor",
            )
            .unwrap_err();
        assert_eq!(stale_edit.cause, Some(ErrorCause::CellChanged));
        let stale_run = session
            .request(
                Request::Run {
                    cell: c1.id.clone(),
                    revision: 2,
                    request_id: "stale-run-rev2".into(),
                },
                "stale-editor",
            )
            .unwrap_err();
        assert_eq!(stale_run.cause, Some(ErrorCause::CellChanged));

        // Redo restoring a removed cell (DuplicateCell -> UndoStructure -> RedoStructure)
        // must ALSO strictly advance the restored cell's revision so stale rev 1 Edit & Run fail!
        let Reply::Cell(c2) = session
            .request(
                Request::DuplicateCell {
                    cell: c1.id.clone(),
                    revision: 3,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(c2.revision, 1);
        session.request(Request::UndoStructure, "cli").unwrap();
        assert_eq!(session.notebook.cells.len(), 1);
        let Reply::Snapshot(after_redo) = session.request(Request::RedoStructure, "cli").unwrap()
        else {
            panic!();
        };
        let restored_c2 = after_redo
            .cells
            .iter()
            .find(|c| c.id == c2.id)
            .expect("c2 restored by redo");
        assert_eq!(restored_c2.revision, 2);
        let stale_c2_edit = session
            .request(
                Request::Edit {
                    cell: c2.id.clone(),
                    revision: 1,
                    source: "stale-c2".into(),
                    run: None,
                },
                "stale-editor",
            )
            .unwrap_err();
        assert_eq!(stale_c2_edit.cause, Some(ErrorCause::CellChanged));
        let stale_c2_run = session
            .request(
                Request::Run {
                    cell: c2.id.clone(),
                    revision: 1,
                    request_id: "stale-c2-run".into(),
                },
                "stale-editor",
            )
            .unwrap_err();
        assert_eq!(stale_c2_run.cause, Some(ErrorCause::CellChanged));

        // Overflow on deleted cell at u64::MAX must abort WITHOUT popping the undo entry!
        let max_id = c2.id.clone();
        session.revisions.insert(max_id.clone(), u64::MAX);
        session
            .highest_cell_revisions
            .insert(max_id.clone(), u64::MAX);
        session.notebook.cells[1].set_source_revision(u64::MAX);
        session
            .request(
                Request::Delete {
                    cell: max_id.clone(),
                    revision: u64::MAX,
                },
                "cli",
            )
            .unwrap();
        let undo_depth_before = session.undo_stack.len();
        let overflow_err = session.request(Request::UndoStructure, "cli").unwrap_err();
        assert_eq!(overflow_err.code, "conflict");
        assert!(overflow_err.message.contains("u64::MAX"));
        assert_eq!(
            session.undo_stack.len(),
            undo_depth_before,
            "u64::MAX overflow must abort WITHOUT popping the undo entry"
        );

        // Unchanged inherited cell with empty `meta` (default source_revision 1) keeps exact
        // untouched metadata across structural undo of an editable cell!
        let mut child_session = dummy_session(dir.path());
        let inherited = StoredCell::new("inherited = 1".into());
        assert!(inherited.meta.is_empty());
        let inherited_id = inherited.id.clone();
        child_session.notebook.cells.push(inherited);
        child_session.revisions.insert(inherited_id.clone(), 1);
        child_session
            .highest_cell_revisions
            .insert(inherited_id.clone(), 1);
        child_session.branch.inherited = 1;
        let Reply::Cell(editable) = child_session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "editable = 2".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        child_session
            .request(
                Request::Delete {
                    cell: editable.id.clone(),
                    revision: 1,
                },
                "cli",
            )
            .unwrap();
        child_session
            .request(Request::UndoStructure, "cli")
            .unwrap();
        assert!(
            child_session.notebook.cells[0].meta.is_empty(),
            "unchanged inherited cell metadata must remain untouched: {:?}",
            child_session.notebook.cells[0].meta
        );
    }

    #[test]
    fn structural_undo_and_redo_preserve_output_generations_on_unchanged_cells() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());
        let Reply::Cell(c1) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "widget_cell = 1".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        let Reply::Cell(c2) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "temp_cell = 2".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        session.notebook.cells[0].outputs.push(Output {
            kind: "display_data".into(),
            data: [("text/plain".into(), "widget".into())].into(),
            ..Default::default()
        });
        session.results.insert(c1.id.clone(), 1);
        session.cell_output_generations.insert(c1.id.clone(), 42);
        session.notebook.cells[1].outputs.push(Output {
            kind: "stream".into(),
            text: Some("temp".into()),
            ..Default::default()
        });
        session.results.insert(c2.id.clone(), 1);
        session.cell_output_generations.insert(c2.id.clone(), 43);

        // Delete c2, then undo delete -> c1's output generation MUST stay 42!
        session
            .request(
                Request::Delete {
                    cell: c2.id.clone(),
                    revision: 1,
                },
                "cli",
            )
            .unwrap();
        session.request(Request::UndoStructure, "cli").unwrap();
        let c1_after_undo = session.cell_state(&session.notebook.cells[0]);
        assert_eq!(
            c1_after_undo.outputs.owner,
            OutputOwner::Cell {
                id: c1.id.clone(),
                generation: 42,
            }
        );
        // Restored c2 gets a fresh generation (not stale 43).
        let c2_after_undo = session.cell_state(&session.notebook.cells[1]);
        assert_ne!(
            c2_after_undo.outputs.owner,
            OutputOwner::Cell {
                id: c2.id.clone(),
                generation: 43,
            }
        );

        // Redo delete -> c1's output generation STILL stays 42!
        session.request(Request::RedoStructure, "cli").unwrap();
        let c1_after_redo = session.cell_state(&session.notebook.cells[0]);
        assert_eq!(
            c1_after_redo.outputs.owner,
            OutputOwner::Cell {
                id: c1.id,
                generation: 42,
            }
        );
    }

    #[test]
    fn run_range_expected_cells_rejects_concurrent_reorder_or_revision_change_without_queueing() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());
        let add = |session: &mut Session, kind: CellKind, source: &str| {
            let Reply::Cell(cell) = session
                .request(
                    Request::Add {
                        kind,
                        source: source.into(),
                        index: None,
                        run: None,
                    },
                    "cli",
                )
                .unwrap()
            else {
                panic!();
            };
            cell
        };
        let c1 = add(&mut session, CellKind::Code, "x = 1");
        let c2 = add(&mut session, CellKind::Code, "y = 2");
        let c3_sql = add(&mut session, CellKind::Sql, "SELECT 1");

        // TUI validated RunAbove(c2) when range was [(c1, 1)].
        let tui_expected_above = vec![(c1.id.clone(), 1)];

        // Concurrently, another editor moves the pending SQL cell c3_sql to index 0 (into c2's Above range!).
        session
            .request(
                Request::MoveCell {
                    cell: c3_sql.id.clone(),
                    revision: 1,
                    target: MoveTarget::Index { index: 0 },
                },
                "other-editor",
            )
            .unwrap();

        // RunAbove with stale expected_cells MUST be rejected with conflict/NotebookChanged
        // BEFORE queueing ANY cell!
        let err = session
            .request(
                Request::RunRange {
                    scope: RunScope::Above,
                    cell: Some(c2.id.clone()),
                    request_id: "range-toctou-above".into(),
                    expected_cells: Some(tui_expected_above),
                },
                "tui",
            )
            .unwrap_err();
        assert_eq!(err.code, "conflict");
        assert_eq!(err.cause, Some(ErrorCause::NotebookChanged));
        assert!(session.pending.is_empty());
        assert!(session.runs.is_empty());

        // Revision change in RunBelow MUST also be rejected before queueing any cell!
        let stale_below = vec![(c2.id.clone(), 1)];
        session
            .request(
                Request::Edit {
                    cell: c2.id.clone(),
                    revision: 1,
                    source: "y = 999".into(),
                    run: None,
                },
                "other-editor",
            )
            .unwrap();
        let err_below = session
            .request(
                Request::RunRange {
                    scope: RunScope::Below,
                    cell: Some(c2.id.clone()),
                    request_id: "range-toctou-below".into(),
                    expected_cells: Some(stale_below),
                },
                "tui",
            )
            .unwrap_err();
        assert_eq!(err_below.code, "conflict");
        assert_eq!(err_below.cause, Some(ErrorCause::NotebookChanged));
        assert!(session.pending.is_empty());
        assert!(session.runs.is_empty());

        // Matching expected_cells queues cleanly.
        let Reply::Runs(runs) = session
            .request(
                Request::RunRange {
                    scope: RunScope::Below,
                    cell: Some(c2.id.clone()),
                    request_id: "range-valid-below".into(),
                    expected_cells: Some(vec![(c2.id, 2)]),
                },
                "tui",
            )
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(runs.len(), 1);
    }

    #[test]
    fn slow_colab_release_replies_immediately_through_session_connection_within_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx.clone());

        // Spawn the lightweight mock worker BEFORE starting the timed request so slow machines
        // never spend connection timeout budget on Python process startup.
        let ready_only_script = r#"
import json, os, socket, sys
with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}) + "\n").encode("utf-8"))
    with sock.makefile("rb") as ch:
        ch.readline()
"#;
        let (wtx, wrx) = mpsc::channel();
        let worker =
            Worker::start_with_script(&real_py, dir.path(), ready_only_script, wtx).unwrap();

        // Coordinate delayed background release with deterministic channels (NO wall-clock sleeps!).
        let (release_started_tx, release_started_rx) = mpsc::channel::<()>();
        let (release_gate_tx, release_gate_rx) = mpsc::channel::<()>();
        let alloc = crate::colab::OwnedColabAllocation::new_with_hook(
            "runtimes/slow-conn-77",
            move |_name| {
                let _ = release_started_tx.send(());
                let _ = release_gate_rx.recv();
                anyhow::bail!("Colab API 503 slow delete failure");
            },
        );

        let (client_sock, server_sock) = UnixStream::pair().unwrap();
        client_sock
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let conn_tx = tx.clone();
        let conn_thread = thread::spawn(move || {
            handle_connection_with_timeouts(
                server_sock,
                &conn_tx,
                ConnectionTimeoutOverrides {
                    colab_switch: Some(Duration::from_millis(50)),
                    ..ConnectionTimeoutOverrides::default()
                },
            )
        });

        let mut client_writer = client_sock.try_clone().unwrap();
        client::send(
            &mut client_writer,
            &Envelope {
                version: STREAM_PROTOCOL_VERSION,
                actor: "cli".into(),
                request: Request::SwitchBackend {
                    target: crate::colab::KernelTarget::ColabNew {
                        variant: "VARIANT_GPU".into(),
                        accelerator: "T4".into(),
                        shape: "SHAPE_STANDARD".into(),
                    },
                },
            },
        )
        .unwrap();

        let Message::Request(_env, respond, _sent, operation_deadline) =
            rx.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("expected SwitchBackend request");
        };
        let deadline = operation_deadline.expect("operation deadline set by handle_connection");
        // Wait for the short operation deadline to elapse, then deliver BackendSwitched while
        // the release hook is gated on `release_gate_rx` (so it CANNOT finish until we unblock it).
        if let Some(wait) = deadline.checked_duration_since(Instant::now()) {
            thread::sleep(wait + Duration::from_millis(5));
        }
        session.on_async(AsyncResult::BackendSwitched {
            actor: "cli".into(),
            deadline,
            result: Ok(PreparedBackendSwitch {
                backend: crate::colab::KernelBackend::Colab {
                    runtime_name: "runtimes/slow-conn-77".into(),
                    variant: "VARIANT_GPU".into(),
                    accelerator: "T4".into(),
                    shape: "SHAPE_STANDARD".into(),
                    label: "Colab · T4".into(),
                    kernel_id: None,
                },
                worker,
                rx: wrx,
                allocation: Some(alloc),
                discovered_python: None,
            }),
            deferred_cleanup: None,
            respond,
        });

        // Reply MUST arrive through the connection EVEN WHILE background release is still blocked!
        let mut reader = BufReader::new(client_sock);
        let reply: Reply = client::receive(&mut reader).unwrap().expect("reply");
        let Reply::Error { message, .. } = reply else {
            panic!("expected error reply");
        };
        assert!(
            message.contains("runtimes/slow-conn-77")
                && message.contains("cleanup pending")
                && message.contains("turbobook colab stop runtimes/slow-conn-77"),
            "{message}"
        );
        conn_thread.join().unwrap().unwrap();

        // Confirm background release entered the hook and unblock it deterministically.
        release_started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("background release task should have started");
        release_gate_tx.send(()).unwrap();

        // Background release completes -> session records & publishes final cleanup error.
        let Message::Async(res) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!("expected ColabReleaseFinished");
        };
        session.on_async(*res);
        assert!(
            session
                .last_colab_cleanup
                .as_deref()
                .is_some_and(|s| s.contains("turbobook colab stop runtimes/slow-conn-77")
                    && s.contains("503")),
            "{:?}",
            session.last_colab_cleanup
        );
        assert!(
            session
                .events
                .iter()
                .any(|e| e.event.kind == "colab_cleanup_failed")
        );
        session.join_background_tasks();
    }

    #[test]
    fn set_sql_meta_and_batch_review_prevalidate_u64_max_before_mutating() {
        use crate::guided::{Action, Candidate, Decision, Mode, Policy, Submission};

        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());

        // 1. SetSqlMeta at u64::MAX must NOT mutate sql_connection or sql_into!
        let Reply::Cell(sql_cell) = session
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
            panic!();
        };
        session.notebook.cells[0].set_sql_connection(Some("orig_conn".into()));
        session.notebook.cells[0].set_sql_into(Some("orig_df".into()));
        session.revisions.insert(sql_cell.id.clone(), u64::MAX);
        session
            .highest_cell_revisions
            .insert(sql_cell.id.clone(), u64::MAX);
        session.notebook.cells[0].set_source_revision(u64::MAX);

        let err = session
            .request(
                Request::SetSqlMeta {
                    id: sql_cell.id.clone(),
                    connection: Some("mutated_conn".into()),
                    into: Some("mutated_df".into()),
                    expected_revision: Some(u64::MAX),
                },
                "cli",
            )
            .unwrap_err();
        assert_eq!(err.code, "conflict");
        assert!(err.message.contains("u64::MAX"));
        assert_eq!(
            session.notebook.cells[0].sql_connection().as_deref(),
            Some("orig_conn")
        );
        assert_eq!(
            session.notebook.cells[0].sql_into().as_deref(),
            Some("orig_df")
        );
        assert_eq!(session.revisions[&sql_cell.id], u64::MAX);

        // 2. Batch review apply where item 2 overflows u64::MAX must leave item 1 completely unchanged!
        let Reply::Cell(c1) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "first = 1".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        let Reply::Cell(c2) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "second = 1".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        session.revisions.insert(c2.id.clone(), u64::MAX);
        session
            .highest_cell_revisions
            .insert(c2.id.clone(), u64::MAX);
        session.notebook.cells[2].set_source_revision(u64::MAX);

        let Reply::Review(review) = session
            .submit_review(
                Submission {
                    turn: "t-max".into(),
                    request_id: "r-max".into(),
                    policy: Policy {
                        mode: Mode::Live,
                        explore_turbo: false,
                        live_turbo: false,
                    },
                    anchor: None,
                    action: Action::Cells {
                        cells: vec![
                            Candidate {
                                cell: Some(c1.id.clone()),
                                revision: Some(1),
                                kind: CellKind::Code,
                                source: "first = 2".into(),
                            },
                            Candidate {
                                cell: Some(c2.id.clone()),
                                revision: Some(u64::MAX),
                                kind: CellKind::Code,
                                source: "second = 2".into(),
                            },
                        ],
                        run: false,
                    },
                },
                "agent:test",
            )
            .unwrap()
        else {
            panic!();
        };
        let batch_err = session
            .resolve_review(&review.id, Decision::Add, "user")
            .unwrap_err();
        assert_eq!(batch_err.code, "conflict");
        assert!(batch_err.message.contains("u64::MAX"));
        assert_eq!(
            session.notebook.cells[1].source, "first = 1",
            "item 1 must NOT be mutated when item 2 overflows u64::MAX"
        );
        assert_eq!(session.revisions[&c1.id], 1);
        assert_eq!(session.notebook.cells[2].source, "second = 1");
        assert_eq!(session.revisions[&c2.id], u64::MAX);
    }

    #[test]
    fn retiring_worker_expired_checkpoints_reconcile_only_after_confirmed_process_exit() {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);
        session.init_family().unwrap();

        let cp_id = "33333333333333333333333333333333";
        let orphan_dir = session.branch.dir_for_test().join("data").join(cp_id);
        let late_file = orphan_dir.join("written_after_eof.bin");
        let mock_script = format!(
            r#"
import json, os, socket, sys, time

with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({{"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}}) + "\n").encode("utf-8"))
    with sock.makefile("rb") as ch:
        ch.readline()
    # Stay alive after socket shutdown and write a late orphan file before exiting!
    time.sleep(0.15)
    os.makedirs(r"{}", exist_ok=True)
    with open(r"{}", "wb") as fh:
        fh.write(b"late-orphan-data")
"#,
            orphan_dir.display(),
            late_file.display()
        );
        let (wtx, wrx) = mpsc::channel();
        let mut worker =
            Worker::start_with_script(&real_py, dir.path(), &mock_script, wtx).unwrap();
        worker.set_shutdown_timeout_for_test(Duration::from_secs(3));
        session.worker_generation = 1;
        session.install_worker(worker);
        session.spawn_worker_forwarder(1, wrx);
        session.expired_checkpoints.insert(
            "exp-retiring-1".into(),
            ExpiredCheckpointOp::Capture {
                checkpoint_id: cp_id.into(),
                backend: crate::colab::KernelBackend::Local,
                runtime_name: None,
                worker_generation: 1,
                late_manifest_sha256: None,
            },
        );

        // Retire worker generation 1 into the background shutdown task.
        let _ = session.finish_backend_switch(crate::colab::KernelBackend::Local, None, "cli");
        assert!(session.retiring_workers.contains_key(&1));

        // Socket shutdown immediately fires WorkerEvent::Disconnected for generation 1 while the
        // retiring process is STILL alive. `on_worker` MUST NOT prematurely remove the expired
        // checkpoint record!
        let mut saw_disconnect = false;
        let mut saw_exited = false;
        let mut saw_forwarder_closed = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !(saw_exited && saw_forwarder_closed) && Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_secs(3)).unwrap() {
                Message::Worker(1, WorkerEvent::Disconnected(msg)) => {
                    saw_disconnect = true;
                    session.on_worker(1, WorkerEvent::Disconnected(msg));
                    assert!(
                        session.expired_checkpoints.contains_key("exp-retiring-1"),
                        "socket disconnect of retiring worker must NOT remove expired cleanup record before process exit"
                    );
                }
                Message::Async(res) => match *res {
                    AsyncResult::OldWorkerExited { generation: 1 } => {
                        assert!(
                            late_file.is_file(),
                            "retiring worker wrote late orphan file before exiting"
                        );
                        session.on_async(*res);
                        saw_exited = true;
                    }
                    AsyncResult::WorkerForwarderClosed { generation: 1 } => {
                        session.on_async(*res);
                        saw_forwarder_closed = true;
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        assert!(saw_disconnect, "expected WorkerEvent::Disconnected");
        assert!(saw_exited, "expected AsyncResult::OldWorkerExited");
        assert!(
            saw_forwarder_closed,
            "expected AsyncResult::WorkerForwarderClosed"
        );
        assert!(
            !late_file.exists() && !orphan_dir.exists(),
            "late orphan checkpoint files MUST be cleaned up after confirmed process exit"
        );
        assert!(session.expired_checkpoints.is_empty());
        assert!(!session.retiring_workers.contains_key(&1));
        session.join_background_tasks();
    }

    #[test]
    fn unresolved_remote_checkpoint_deletion_persists_across_session_restart() {
        use crate::branches::BranchRequest;

        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("restart_del.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();

        let cp_id = "44444444444444444444444444444444";
        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/restart-del-rt".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: None,
        };

        // Session 1 starts deletion and hits timeout -> persists `unresolved: true` in family.json.
        {
            let (tx, _rx) = mpsc::channel();
            let mut s1 = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);
            s1.init_family().unwrap();
            s1.backend = colab_backend.clone();
            let frozen_path = s1.branch.dir_for_test().join(format!("{cp_id}.tb"));
            let mut frozen = s1.notebook.clone();
            let context_hash = storage::write_notebook(&frozen_path, &mut frozen).unwrap();
            let family_path = s1.branch.dir_for_test().join("family.json");
            let mut raw_family: Value = storage::read_optional(&family_path).unwrap().unwrap();
            let root_branch_id = raw_family["nodes"][0]["info"]["id"].clone();
            raw_family["points"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "info": {
                        "id": cp_id,
                        "branch": root_branch_id,
                        "cell": s1.notebook.cells[0].id,
                        "run": "run-restart-del",
                        "created_ms": 1,
                        "names": ["x"],
                        "size_bytes": 128,
                        "pinned": false,
                        "available": true,
                        "location": "Colab · T4",
                        "downloaded": false,
                        "colab": true
                    },
                    "manifest": "a".repeat(64),
                    "context_hash": context_hash,
                    "parent_hash": "b".repeat(64),
                    "backend": colab_backend,
                    "python": "/usr/bin/python3",
                    "pending_op": {
                        "kind": "deleting",
                        "session": s1.config.id.clone()
                    }
                }));
            storage::write_json(&family_path, &raw_family).unwrap();
            let _ = s1.fail_async_delete_unresolved(cp_id, "timed out".into(), None);
        }
        // Session 1 is now dropped (no live socket exists!).

        // Reopen in a brand-new Session 2 with a different session ID!
        let (tx2, _rx2) = mpsc::channel();
        let config2 = Config {
            id: "fedcba9876543210fedcba9876543210".into(),
            root: dir.path().to_path_buf(),
            path: Some(nb_path),
            lifetime: Lifetime::Headless,
            explicit_python: None,
            python: PathBuf::new(),
            cwd: dir.path().to_path_buf(),
        };
        let mut s2 = Session::load(config2, tx2).unwrap();
        s2.recovery_path = dir.path().join("recovery2.json");

        // `pin` and `branch` MUST STILL be blocked across restart!
        let pin_err = s2
            .request(
                Request::Branch {
                    action: BranchRequest::PinCheckpoint {
                        checkpoint: cp_id.into(),
                        pinned: true,
                    },
                },
                "cli",
            )
            .unwrap_err();
        assert!(
            pin_err.message.contains("being deleted"),
            "{}",
            pin_err.message
        );
        let branch_err = s2
            .request(
                Request::Branch {
                    action: BranchRequest::CreateBranch {
                        checkpoint: cp_id.into(),
                        name: "after-restart".into(),
                    },
                },
                "cli",
            )
            .unwrap_err();
        assert!(
            branch_err.message.contains("unavailable"),
            "{}",
            branch_err.message
        );

        // A detached probe finding the runtime still active MUST preserve the unresolved state!
        let probe_reply = s2.finish_colab_delete_probe(
            cp_id,
            "runtimes/restart-del-rt",
            crate::colab::RuntimeProbe::Found(crate::colab::ColabRuntime {
                name: "runtimes/restart-del-rt".into(),
                runtime_spec: crate::colab::ColabRuntimeSpec {
                    variant: "VARIANT_GPU".into(),
                    accelerator: "T4".into(),
                    shape: "SHAPE_STANDARD".into(),
                },
                version: None,
                connection_info: None,
            }),
        );
        assert!(matches!(probe_reply, Reply::Error { .. }));
        assert!(
            s2.request(
                Request::Branch {
                    action: BranchRequest::PinCheckpoint {
                        checkpoint: cp_id.into(),
                        pinned: true,
                    },
                },
                "cli",
            )
            .is_err(),
            "detached probe returning Found must keep unresolved delete blocking pin"
        );

        // Mismatched reply ID in `finish_async_delete` MUST also preserve persisted `unresolved: true`!
        let mismatch_reply = s2.finish_async_delete(
            cp_id,
            serde_json::json!({"checkpoint_id": "wrong-id"}),
            None,
            None,
        );
        assert!(matches!(mismatch_reply, Reply::Error { .. }));
        assert!(
            s2.request(
                Request::Branch {
                    action: BranchRequest::PinCheckpoint {
                        checkpoint: cp_id.into(),
                        pinned: true,
                    },
                },
                "cli",
            )
            .is_err(),
            "mismatched reply ID must preserve persisted unresolved delete blocking pin"
        );
        assert!(
            s2.request(
                Request::Branch {
                    action: BranchRequest::CreateBranch {
                        checkpoint: cp_id.into(),
                        name: "after-mismatch".into(),
                    },
                },
                "cli",
            )
            .is_err(),
            "mismatched reply ID must preserve persisted unresolved delete blocking branch"
        );

        // Reconnect succeeding with a dead/closed worker where `start_checkpoint` fails MUST ALSO
        // preserve persisted `unresolved: true` in family.json and keep `pin`/`branch` blocked!
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let exit_after_ready = r#"
import json, os, socket, sys, time
with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}) + "\n").encode("utf-8"))
    time.sleep(0.05)
"#;
        let (wtx, wrx) = mpsc::channel();
        let dead_worker =
            Worker::start_with_script(&real_py, dir.path(), exit_after_ready, wtx).unwrap();
        // Wait briefly for child to close its socket so `start_checkpoint` write fails with EPIPE.
        let _ = wrx.recv_timeout(Duration::from_secs(2));
        s2.backend = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/restart-del-rt".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: None,
        };
        let (rtx, rrx) = mpsc::sync_channel(1);
        s2.finish_checkpoint_worker_reconnect(
            branches::PendingReconnectCheckpoint::Delete {
                checkpoint_id: cp_id.into(),
                runtime_name: "runtimes/restart-del-rt".into(),
                manifest: "a".repeat(64),
                py_hint: None,
                was_unresolved: true,
                op_id: None,
            },
            s2.worker_generation,
            s2.backend.clone(),
            Instant::now() + CHECKPOINT_OP_TIMEOUT,
            branches::ReconnectWorkerOutcome::Ready {
                worker: Box::new(dead_worker),
                rx: wrx,
                restored: true,
            },
            None,
            rtx,
        );
        assert!(matches!(rrx.recv().unwrap(), Reply::Error { .. }));
        let family_after_reconnect_err: Value =
            storage::read_optional(&s2.branch.dir_for_test().join("family.json"))
                .unwrap()
                .unwrap();
        assert_eq!(
            family_after_reconnect_err["points"][0]["pending_op"]["unresolved"],
            Value::Bool(true),
            "reconnect send failure must preserve persisted unresolved=true in family.json"
        );
        assert!(
            s2.request(
                Request::Branch {
                    action: BranchRequest::PinCheckpoint {
                        checkpoint: cp_id.into(),
                        pinned: true,
                    },
                },
                "cli",
            )
            .is_err(),
            "reconnect send failure must keep unresolved delete blocking pin"
        );
        assert!(
            s2.request(
                Request::Branch {
                    action: BranchRequest::CreateBranch {
                        checkpoint: cp_id.into(),
                        name: "after-reconnect-send-err".into(),
                    },
                },
                "cli",
            )
            .is_err(),
            "reconnect send failure must keep unresolved delete blocking branch"
        );

        // Explicit `--prune` succeeds and removes the unresolved checkpoint!
        let Reply::Branch(state) = s2
            .request(
                Request::Branch {
                    action: BranchRequest::PruneCheckpoint {
                        checkpoint: cp_id.into(),
                    },
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        assert!(state.checkpoints.is_empty());
    }

    #[test]
    fn drive_pull_translates_fresh_result_revision_and_preserves_stale_result_revision() {
        let dir = tempfile::tempdir().unwrap();
        let actor = Actor {
            id: "colab".into(),
            kind: ActorKind::Cli,
        };
        for filename in ["res_rev.tb", "res_rev.ipynb"] {
            let nb_path = dir.path().join(filename);
            let mut local_fresh = StoredCell::new("x = 1".into());
            local_fresh.id = "cell-fresh".into();
            local_fresh.set_source_revision(3);
            let mut local_stale = StoredCell::new("y = 1".into());
            local_stale.id = "cell-stale".into();
            local_stale.set_source_revision(4);
            let mut local_nb = Notebook {
                cells: vec![local_fresh, local_stale],
                ..Notebook::default()
            };
            let sha = storage::write_notebook(&nb_path, &mut local_nb).unwrap();
            crate::drive::save_manifest(
                &nb_path,
                &crate::drive::DriveSyncManifest {
                    file_id: "1ResRevTest12345".into(),
                    name: filename.into(),
                    web_view_link: None,
                    head_revision_id: Some("rev-1".into()),
                    remote_modified_time: None,
                    last_synced_at: None,
                    last_synced_sha256: Some(sha),
                    conflict: false,
                    conflict_message: None,
                },
            )
            .unwrap();

            let (tx, _rx) = mpsc::channel();
            let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);

            // Incoming remote has identical source:
            // - cell-fresh: source_revision=1, result_revision=1 (FRESH for incoming source!)
            // - cell-stale: source_revision=2, result_revision=1 (STALE < 2!)
            let mut remote_fresh = StoredCell::new("x = 1".into());
            remote_fresh.id = "cell-fresh".into();
            remote_fresh.set_source_revision(1);
            remote_fresh.record_result(1, &actor);
            let mut remote_stale = StoredCell::new("y = 1".into());
            remote_stale.id = "cell-stale".into();
            remote_stale.set_source_revision(2);
            remote_stale.record_result(1, &actor);
            let remote_nb = Notebook {
                cells: vec![remote_fresh, remote_stale],
                ..Notebook::default()
            };
            let staged =
                crate::drive::test_stage_drive_pull(&nb_path, &remote_nb, "rev-2").unwrap();
            let (resp_tx, resp_rx) = mpsc::sync_channel(1);
            session.drive_sync_in_flight = true;
            session.on_async(AsyncResult::DrivePull {
                actor: "cli".into(),
                path: nb_path.clone(),
                discard_local: false,
                expected_revision: session.revision,
                expected_file_hash: session.file_hash.clone(),
                expected_draft_generation: session.draft_generation,
                result: Ok(staged),
                respond: resp_tx,
            });
            assert!(matches!(resp_rx.recv().unwrap(), Reply::DriveSynced(_)));

            // Fresh incoming result translated alongside preserved source_revision 3!
            assert_eq!(session.revisions["cell-fresh"], 3);
            assert_eq!(session.notebook.cells[0].source_revision(), 3);
            assert_eq!(session.notebook.cells[0].result_revision(), Some(3));
            // Genuinely stale incoming result left untouched at 1 while source_revision is 4!
            assert_eq!(session.revisions["cell-stale"], 4);
            assert_eq!(session.notebook.cells[1].source_revision(), 4);
            assert_eq!(session.notebook.cells[1].result_revision(), Some(1));

            // Reopen from disk confirms persisted metadata matches.
            let (disk_nb, _) = storage::read_notebook(&nb_path).unwrap();
            assert_eq!(disk_nb.cells[0].source_revision(), 3);
            assert_eq!(disk_nb.cells[0].result_revision(), Some(3));
            assert_eq!(disk_nb.cells[1].source_revision(), 4);
            assert_eq!(disk_nb.cells[1].result_revision(), Some(1));
        }
    }

    #[test]
    fn drive_pull_post_replacement_dir_fsync_failure_reloads_session_and_leaves_drive_unsynced() {
        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("fsync_err_pull.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 'before'".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);

        let remote_nb = Notebook {
            cells: vec![StoredCell::new("x = 'after_fsync_fail'".into())],
            ..Notebook::default()
        };
        let staged = crate::drive::test_stage_drive_pull(&nb_path, &remote_nb, "rev-2").unwrap();
        let abs_nb = storage::absolute(&nb_path).unwrap();
        storage::inject_post_persist_sync_fault(abs_nb.clone());

        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        session.drive_sync_in_flight = true;
        session.on_async(AsyncResult::DrivePull {
            actor: "cli".into(),
            path: nb_path.clone(),
            discard_local: false,
            expected_revision: session.revision,
            expected_file_hash: session.file_hash.clone(),
            expected_draft_generation: session.draft_generation,
            result: Ok(staged),
            respond: resp_tx,
        });
        let reply = resp_rx.recv().unwrap();
        let Reply::DriveSyncCommittedWithError {
            ref outcome,
            ref message,
        } = reply
        else {
            panic!("expected DriveSyncCommittedWithError on durability failure, got {reply:?}");
        };
        assert_eq!(outcome.local_path, abs_nb);
        assert_ne!(outcome.drive.state, crate::drive::DriveSyncState::Synced);
        assert!(message.contains("durability sync failed"), "{message}");
        let checked_err = reply.checked().unwrap_err();
        let refusal = checked_err
            .downcast_ref::<SessionRefusal>()
            .expect("checked() must map DriveSyncCommittedWithError to SessionRefusal");
        assert_eq!(refusal.code, "drive_sync_incomplete");
        assert!(refusal.message.contains("durability sync failed"));

        // Session reloaded committed bytes from disk and updated file_hash!
        assert_eq!(session.notebook.cells[0].source, "x = 'after_fsync_fail'");
        let (_, disk_hash) = storage::read_notebook(&nb_path).unwrap();
        assert_eq!(session.file_hash.as_deref(), Some(disk_hash.as_str()));

        // Drive status is unsynced/failed (NEVER Synced!) and NO drive_synced event was emitted!
        let drive_meta = session.snapshot().drive.expect("drive status present");
        assert_ne!(drive_meta.state, crate::drive::DriveSyncState::Synced);
        assert!(
            !session
                .events
                .iter()
                .any(|e| e.event.kind == "drive_synced"),
            "must NOT publish drive_synced on durability error"
        );
        assert!(
            session
                .events
                .iter()
                .any(|e| e.event.kind == "drive_sync_failed")
        );

        // Subsequent Save succeeds cleanly without FileChanged!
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
    }

    #[test]
    fn committed_checkpoint_with_catalog_dir_fsync_failure_records_review_as_approved() {
        use crate::guided::{Action, BranchProposal, Decision, Mode, Policy, Submission};

        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());
        let Reply::Cell(cell) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "x = 7".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        session.init_family().unwrap();
        let family_path = session.branch.dir_for_test().join("family.json");
        let cp_id = "55555555555555555555555555555555";
        let data_dir = session.branch.dir_for_test().join("data").join(cp_id);
        fs::create_dir_all(&data_dir).unwrap();
        fs::write(data_dir.join("manifest.json"), b"{}").unwrap();

        let Reply::Review(review) = session
            .submit_review(
                Submission {
                    turn: "t-cp-fsync".into(),
                    request_id: "r-cp-fsync".into(),
                    policy: Policy {
                        mode: Mode::Explore,
                        explore_turbo: false,
                        live_turbo: false,
                    },
                    anchor: None,
                    action: Action::Branch {
                        proposal: BranchProposal::CreateCheckpoint {
                            names: vec!["x".into()],
                        },
                    },
                },
                "agent:cp",
            )
            .unwrap()
        else {
            panic!();
        };
        let pending = branches::PendingCapture {
            checkpoint_id: cp_id.into(),
            cell: cell.id,
            run: "run-cp-fsync".into(),
            names: vec!["x".into()],
            frozen_cells: session.notebook.cells.clone(),
            parent_hash: "a".repeat(64),
            backend: crate::colab::KernelBackend::Local,
            review: Some((review.id.clone(), "user".into())),
        };

        storage::inject_post_persist_sync_fault(family_path);
        let reply = session.finish_async_capture(
            pending,
            serde_json::json!({
                "checkpoint_id": cp_id,
                "manifest_sha256": "b".repeat(64),
                "size_bytes": 16
            }),
            None,
            None,
        );
        let Reply::Error { message, .. } = reply else {
            panic!("expected durability warning reply");
        };
        assert!(
            message.contains("committed to the catalog before sync failed"),
            "{message}"
        );

        // Because catalog reread confirmed the checkpoint IS committed on disk, the review
        // MUST record Decision::Allow (Approved) rather than Decision::Reject!
        let Reply::Review(by_get) = session
            .request(
                Request::GetReview {
                    id: review.id.clone(),
                },
                "agent:cp",
            )
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(by_get.decision, Some(Decision::Allow));
        let Reply::Review(by_status) = session
            .request(Request::ReviewStatus { id: review.id }, "agent:cp")
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(by_status.decision, Some(Decision::Allow));
    }

    #[test]
    fn review_status_checks_session_level_outcomes_after_restart_disconnect_and_compaction() {
        use crate::guided::{Action, Candidate, Decision, Mode, Policy, Submission};

        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());
        let Reply::Review(review) = session
            .submit_review(
                Submission {
                    turn: "turn-rs".into(),
                    request_id: "req-rs".into(),
                    policy: Policy {
                        mode: Mode::Live,
                        explore_turbo: false,
                        live_turbo: false,
                    },
                    anchor: None,
                    action: Action::Cells {
                        cells: vec![Candidate {
                            cell: None,
                            revision: None,
                            kind: CellKind::Code,
                            source: "z = 1".into(),
                        }],
                        run: false,
                    },
                },
                "agent:rs",
            )
            .unwrap()
        else {
            panic!();
        };
        session
            .resolve_review(&review.id, Decision::Add, "user")
            .unwrap();
        // EndAgentTurn compacts the closed review out of `self.guided.reviews`.
        session
            .request(
                Request::EndAgentTurn {
                    turn: "turn-rs".into(),
                    cancel: false,
                },
                "agent:rs",
            )
            .unwrap();
        // Kernel restart also clears `self.guided`.
        session
            .request(Request::RestartKernel { python: None }, "cli")
            .unwrap();

        // Request::ReviewStatus MUST still return the decided review from `self.review_outcomes`!
        let Reply::Review(status) = session
            .request(
                Request::ReviewStatus {
                    id: review.id.clone(),
                },
                "agent:rs",
            )
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(status.id, review.id);
        assert_eq!(status.decision, Some(Decision::Add));
    }

    #[test]
    fn store_build_recent_history_guard_matches_feature_cfg() {
        #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
        assert!(!session_records_recent_paths());
        #[cfg(not(all(target_os = "macos", feature = "mac-app-store")))]
        assert!(session_records_recent_paths());
    }

    #[test]
    fn python_discovery_respects_single_absolute_deadline_during_slow_probe() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let slow_py = dir.path().join("slow-python");
        fs::write(&slow_py, "#!/bin/sh\nsleep 10\n").unwrap();
        fs::set_permissions(&slow_py, fs::Permissions::from_mode(0o700)).unwrap();

        let started = Instant::now();
        let deadline = started + Duration::from_millis(180);
        let err =
            client::resolve_python_with_version_deadline(Some(&slow_py), dir.path(), deadline)
                .unwrap_err();
        let elapsed = started.elapsed();
        assert!(format!("{err:#}").contains("timed out"), "{err:#}");
        assert!(
            elapsed < Duration::from_secs(2),
            "slow python discovery exceeded deadline: {elapsed:?}"
        );
    }

    #[test]
    fn mixed_review_batch_insert_then_edit_updates_target_by_id_and_preserves_order() {
        use crate::guided::{Action, Candidate, Decision, Mode, Policy, Submission};

        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());
        let Reply::Cell(cell_a) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "a = 1".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        let Reply::Cell(cell_b) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "b = 1".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        let Reply::Cell(cell_c) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "c = 1".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };

        // Proposal anchored after A: Insert X first, then Edit C!
        let Reply::Review(review) = session
            .submit_review(
                Submission {
                    turn: "turn-mix".into(),
                    request_id: "req-mix".into(),
                    policy: Policy {
                        mode: Mode::Live,
                        explore_turbo: false,
                        live_turbo: false,
                    },
                    anchor: Some((cell_a.id.clone(), 1)),
                    action: Action::Cells {
                        cells: vec![
                            Candidate {
                                cell: None,
                                revision: None,
                                kind: CellKind::Code,
                                source: "x = 1".into(),
                            },
                            Candidate {
                                cell: Some(cell_c.id.clone()),
                                revision: Some(1),
                                kind: CellKind::Code,
                                source: "c = 2".into(),
                            },
                        ],
                        run: true,
                    },
                },
                "agent:mix",
            )
            .unwrap()
        else {
            panic!();
        };

        let Reply::Review(resolved) = session
            .resolve_review(&review.id, Decision::Run, "user")
            .unwrap()
        else {
            panic!();
        };

        assert_eq!(session.notebook.cells.len(), 4);
        assert_eq!(session.notebook.cells[0].id, cell_a.id);
        assert_eq!(session.notebook.cells[0].source, "a = 1");
        assert_eq!(session.revisions[&cell_a.id], 1);
        assert_eq!(session.notebook.cells[0].source_revision(), 1);

        let cell_x_id = session.notebook.cells[1].id.clone();
        assert_ne!(cell_x_id, cell_a.id);
        assert_ne!(cell_x_id, cell_b.id);
        assert_ne!(cell_x_id, cell_c.id);
        assert_eq!(session.notebook.cells[1].source, "x = 1");
        assert_eq!(session.revisions[&cell_x_id], 1);
        assert_eq!(session.notebook.cells[1].source_revision(), 1);

        // Cell B MUST be completely untouched (source AND revision)!
        assert_eq!(session.notebook.cells[2].id, cell_b.id);
        assert_eq!(session.notebook.cells[2].source, "b = 1");
        assert_eq!(session.revisions[&cell_b.id], 1);
        assert_eq!(session.notebook.cells[2].source_revision(), 1);

        // Cell C MUST receive the edit at its shifted index (3) with rev 2!
        assert_eq!(session.notebook.cells[3].id, cell_c.id);
        assert_eq!(session.notebook.cells[3].source, "c = 2");
        assert_eq!(session.revisions[&cell_c.id], 2);
        assert_eq!(session.notebook.cells[3].source_revision(), 2);

        // Returned cells MUST preserve original proposal order: [X, C].
        assert_eq!(
            resolved.cells,
            vec![(cell_x_id.clone(), 1), (cell_c.id.clone(), 2)]
        );
        // Queued runs MUST match exact order and edited source.
        assert_eq!(resolved.runs.len(), 2);
        let run0 = &session.runs[&resolved.runs[0]];
        let run1 = &session.runs[&resolved.runs[1]];
        assert_eq!(run0.cell.as_deref(), Some(cell_x_id.as_str()));
        assert_eq!(run0.revision, Some(1));
        assert_eq!(run0.source, "x = 1");
        assert_eq!(run1.cell.as_deref(), Some(cell_c.id.as_str()));
        assert_eq!(run1.revision, Some(2));
        assert_eq!(run1.source, "c = 2");
    }

    #[test]
    fn colab_startup_failure_with_37s_remaining_defers_cleanup_and_replies_within_connection_deadline()
     {
        let now = Instant::now();
        // Deletion timeout (45s) + reply margin (5s) = 50s threshold: 36-37s remaining MUST defer!
        assert!(should_defer_colab_cleanup(
            now + Duration::from_secs(36),
            now
        ));
        assert!(should_defer_colab_cleanup(
            now + Duration::from_secs(37),
            now
        ));
        assert!(should_defer_colab_cleanup(
            now + Duration::from_secs(49),
            now
        ));
        assert!(!should_defer_colab_cleanup(
            now + Duration::from_secs(50),
            now
        ));

        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx.clone());
        let (release_started_tx, release_started_rx) = mpsc::channel::<()>();
        let (release_gate_tx, release_gate_rx) = mpsc::channel::<()>();
        let alloc =
            crate::colab::OwnedColabAllocation::new_with_hook("runtimes/defer-37s", move |name| {
                let _ = release_started_tx.send(());
                let _ = release_gate_rx.recv();
                Ok(name.to_owned())
            });

        let (client_sock, server_sock) = UnixStream::pair().unwrap();
        client_sock
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let conn_tx = tx.clone();
        let conn_thread = thread::spawn(move || {
            handle_connection_with_timeouts(
                server_sock,
                &conn_tx,
                ConnectionTimeoutOverrides {
                    colab_switch: Some(Duration::from_secs(37)),
                    ..ConnectionTimeoutOverrides::default()
                },
            )
        });
        let mut client_writer = client_sock.try_clone().unwrap();
        client::send(
            &mut client_writer,
            &Envelope {
                version: STREAM_PROTOCOL_VERSION,
                actor: "cli".into(),
                request: Request::SwitchBackend {
                    target: crate::colab::KernelTarget::ColabNew {
                        variant: "VARIANT_GPU".into(),
                        accelerator: "T4".into(),
                        shape: "SHAPE_STANDARD".into(),
                    },
                },
            },
        )
        .unwrap();

        let Message::Request(_env, respond, _sent, operation_deadline) =
            rx.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("expected SwitchBackend request");
        };
        let deadline = operation_deadline.expect("operation deadline");
        assert!(
            should_defer_colab_cleanup(deadline, Instant::now()),
            "37s remaining budget must defer Colab cleanup to tracked background release task"
        );

        // Deliver startup failure with deferred cleanup while release hook is still blocked.
        session.on_async(AsyncResult::BackendSwitched {
            actor: "cli".into(),
            deadline,
            result: Err(anyhow::anyhow!("remote Jupyter kernel handshake failed")),
            deferred_cleanup: Some((None, Some(alloc))),
            respond,
        });

        let mut reader = BufReader::new(client_sock);
        let reply: Reply = client::receive(&mut reader).unwrap().expect("reply");
        let Reply::Error { message, .. } = reply else {
            panic!("expected immediate error reply");
        };
        assert!(
            message.contains("runtimes/defer-37s")
                && message.contains("cleanup pending")
                && message.contains("turbobook colab stop runtimes/defer-37s"),
            "{message}"
        );
        conn_thread.join().unwrap().unwrap();

        // Background task starts and completes after gate opens.
        release_started_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        release_gate_tx.send(()).unwrap();
        let Message::Async(res) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!("expected ColabReleaseFinished");
        };
        session.on_async(*res);
        assert!(
            session
                .events
                .iter()
                .any(|e| e.event.kind == "colab_cleanup_completed")
        );
        session.join_background_tasks();
    }

    #[test]
    fn unconfirmed_colab_allocation_reports_skipped_deletion_and_emits_final_event() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);

        // Case 1: Deferred cleanup with unconfirmed allocation (`created: false`).
        let unconfirmed =
            crate::colab::OwnedColabAllocation::new_unconfirmed("runtimes/unconfirmed-55");
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        session.on_async(AsyncResult::BackendSwitched {
            actor: "cli".into(),
            deadline: Instant::now() - Duration::from_secs(1),
            result: Err(anyhow::anyhow!("Colab worker startup timed out")),
            deferred_cleanup: Some((None, Some(unconfirmed))),
            respond: resp_tx,
        });
        let Reply::Error { message, .. } = resp_rx.recv().unwrap() else {
            panic!("expected error reply");
        };
        assert!(
            !message.contains("cleanup pending"),
            "unconfirmed allocation must NEVER report cleanup pending: {message}"
        );
        assert!(
            message.contains("automatic deletion was skipped because ownership was unconfirmed")
                && message.contains("turbobook colab runtimes")
                && message.contains("turbobook colab stop runtimes/unconfirmed-55"),
            "{message}"
        );
        assert!(
            session
                .last_colab_cleanup
                .as_deref()
                .is_some_and(|s| s.contains("skipped")
                    && s.contains("turbobook colab stop runtimes/unconfirmed-55")),
            "{:?}",
            session.last_colab_cleanup
        );
        assert!(
            session
                .events
                .iter()
                .any(|e| e.event.kind == "colab_cleanup_skipped"),
            "expected colab_cleanup_skipped final outcome event"
        );
        assert!(
            !session
                .pending_release_runtimes
                .contains("runtimes/unconfirmed-55"),
            "unconfirmed skipped allocation must not block future attachment"
        );

        // Case 2: `AsyncResult::ColabReleaseFinished { result: Ok(None) }` is NOT silently dropped.
        session.last_colab_cleanup = None;
        session.events.clear();
        session.on_async(AsyncResult::ColabReleaseFinished {
            actor: "cli".into(),
            runtime_name: Some("runtimes/unconfirmed-56".into()),
            result: Ok(None),
        });
        assert!(
            session
                .last_colab_cleanup
                .as_deref()
                .is_some_and(|s| s.contains("skipped")
                    && s.contains("turbobook colab stop runtimes/unconfirmed-56")),
            "{:?}",
            session.last_colab_cleanup
        );
        assert!(
            session
                .events
                .iter()
                .any(|e| e.event.kind == "colab_cleanup_skipped")
        );
    }

    #[test]
    fn worker_error_and_catalog_read_error_preserve_unresolved_remote_delete() {
        use crate::branches::BranchRequest;

        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("unresolved_err.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
        session.init_family().unwrap();

        let cp_id = "77777777777777777777777777777777";
        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/unresolved-err-rt".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: None,
        };
        session.backend = colab_backend.clone();
        let frozen_path = session.branch.dir_for_test().join(format!("{cp_id}.tb"));
        let mut frozen = session.notebook.clone();
        let ctx_hash = storage::write_notebook(&frozen_path, &mut frozen).unwrap();
        let family_path = session.branch.dir_for_test().join("family.json");
        let mut raw_family: Value = storage::read_optional(&family_path).unwrap().unwrap();
        let branch_id = raw_family["nodes"][0]["info"]["id"].clone();
        raw_family["points"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "info": {
                    "id": cp_id,
                    "branch": branch_id,
                    "cell": session.notebook.cells[0].id,
                    "run": "run-1",
                    "created_ms": 1,
                    "names": ["x"],
                    "size_bytes": 64,
                    "pinned": false,
                    "available": true,
                    "location": "Colab · T4",
                    "downloaded": false,
                    "colab": true
                },
                "manifest": "e".repeat(64),
                "context_hash": ctx_hash,
                "parent_hash": "d".repeat(64),
                "backend": colab_backend,
                "python": "/usr/bin/python3"
            }));
        storage::write_json(&family_path, &raw_family).unwrap();

        // Mark unresolved remote delete (simulating timed-out DeleteCheckpoint).
        let _ = session.fail_async_delete_unresolved(cp_id, "delete timed out".into(), None);

        let assert_still_blocked = |s: &mut Session, phase: &str| {
            let fam: Value = storage::read_optional(&family_path).unwrap().unwrap();
            assert_eq!(
                fam["points"][0]["pending_op"]["unresolved"],
                Value::Bool(true),
                "{phase}: family.json must preserve unresolved=true"
            );
            assert!(
                s.request(
                    Request::Branch {
                        action: BranchRequest::PinCheckpoint {
                            checkpoint: cp_id.into(),
                            pinned: true,
                        },
                    },
                    "cli",
                )
                .is_err(),
                "{phase}: pin must stay blocked"
            );
            assert!(
                s.request(
                    Request::Branch {
                        action: BranchRequest::CreateBranch {
                            checkpoint: cp_id.into(),
                            name: format!("branch-{phase}"),
                        },
                    },
                    "cli",
                )
                .is_err(),
                "{phase}: branch creation must stay blocked"
            );
        };

        // 1. Delayed worker error in `finish_expired_delete` MUST preserve unresolved=true!
        session.finish_expired_delete(cp_id, Value::Null, Some("transient 503 error".into()), None);
        assert_still_blocked(&mut session, "after_finish_expired_delete_error");

        // 2. Retry worker error (with NO checkpoint_id in result) in `finish_async_delete` MUST preserve unresolved=true!
        let reply = session.finish_async_delete(
            cp_id,
            Value::Null,
            Some("worker error without checkpoint_id".into()),
            None,
        );
        assert!(matches!(reply, Reply::Error { .. }));
        assert_still_blocked(&mut session, "after_finish_async_delete_error");

        // 3. Catalog read failure during `clear_or_preserve_unresolved_delete` MUST fail closed!
        let saved_family = fs::read(&family_path).unwrap();
        fs::write(&family_path, b"{not valid json").unwrap();
        session.clear_or_preserve_unresolved_delete(cp_id);
        fs::write(&family_path, &saved_family).unwrap();
        assert_still_blocked(&mut session, "after_catalog_read_error");

        // 4. Explicit `--prune` cleanly removes the unresolved checkpoint.
        session
            .request(
                Request::Branch {
                    action: BranchRequest::PruneCheckpoint {
                        checkpoint: cp_id.into(),
                    },
                },
                "cli",
            )
            .unwrap();
        let fam_after: Value = storage::read_optional(&family_path).unwrap().unwrap();
        assert!(fam_after["points"].as_array().unwrap().is_empty());
    }

    #[test]
    fn late_colab_capture_reply_from_retiring_worker_waits_for_exit_and_never_deletes_on_wrong_runtime()
     {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);
        session.init_family().unwrap();

        let cp_id = "88888888888888888888888888888888";
        let manifest_sha = "a".repeat(64);
        let orphan_dir = session.branch.dir_for_test().join("data").join(cp_id);
        fs::create_dir_all(&orphan_dir).unwrap();
        fs::write(orphan_dir.join("tmp.bin"), b"data").unwrap();

        let colab_a = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/colab-a".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: None,
        };
        let colab_b = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/colab-b".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "L4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · L4".into(),
            kernel_id: None,
        };

        let make_logging_worker = |log_path: &Path| {
            let script = format!(
                r#"
import json, os, socket, sys

def send(sock, obj):
    sock.sendall((json.dumps(obj) + "\n").encode("utf-8"))

with socket.socket(fileno=int(sys.argv[1])) as sock:
    send(sock, {{"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}})
    with sock.makefile("rb") as ch:
        while line := ch.readline():
            msg = json.loads(line)
            with open(r"{}", "a") as fh:
                fh.write(json.dumps(msg) + "\n")
            if msg.get("command") == "inspect_vars":
                send(sock, {{"event": "variables", "request_id": msg["request_id"], "variables": []}})
"#,
                log_path.display()
            );
            let (wtx, wrx) = mpsc::channel();
            let w = Worker::start_with_script(&real_py, dir.path(), &script, wtx).unwrap();
            (w, wrx)
        };

        // Start on Colab A (gen 1) with an expired capture op.
        session.backend = colab_a.clone();
        session.worker_generation = 1;
        session.expired_checkpoints.insert(
            "late-cap-a".into(),
            ExpiredCheckpointOp::Capture {
                checkpoint_id: cp_id.into(),
                backend: colab_a.clone(),
                runtime_name: Some("runtimes/colab-a".into()),
                worker_generation: 1,
                late_manifest_sha256: None,
            },
        );
        // Simulate switching to Colab B (gen 2) while worker A (gen 1) is still retiring!
        session.retiring_workers.insert(
            1,
            RetiringWorkerState {
                process_exited: false,
                forwarder_closed: true,
            },
        );
        session.worker_generation = 2;
        session.backend = colab_b;
        let log_b = dir.path().join("worker_b.log");
        let (worker_b, wrx_b) = make_logging_worker(&log_b);
        session.install_worker(worker_b);

        // Late successful capture reply arrives from retiring worker A (gen 1) BEFORE worker A exits.
        session.on_worker(
            1,
            WorkerEvent::Checkpoint {
                request_id: "late-cap-a".into(),
                result: serde_json::json!({
                    "checkpoint_id": cp_id,
                    "manifest_sha256": manifest_sha,
                    "size_bytes": 128,
                }),
                error: None,
            },
        );

        // Cleanup record MUST stay attached until retiring worker A exits; local dir untouched!
        assert!(
            session.expired_checkpoints.contains_key("late-cap-a"),
            "late capture reply from retiring worker must stay attached until OldWorkerExited"
        );
        assert!(
            orphan_dir.exists(),
            "local orphan dir must not be removed before retiring worker process exits"
        );

        // Now retiring worker A confirms process exit!
        session.on_async(AsyncResult::OldWorkerExited { generation: 1 });
        assert!(session.expired_checkpoints.is_empty());
        assert!(
            !orphan_dir.exists(),
            "local orphan dir must be cleaned up after retiring worker exits"
        );
        // Unresolved remote cleanup MUST be retained for Colab A (NOT sent to Colab B!).
        let retained = session
            .unresolved_remote_capture_cleanups
            .get(cp_id)
            .expect("unresolved remote cleanup must be retained for runtimes/colab-a");
        assert_eq!(retained.runtime_name, "runtimes/colab-a");
        assert_eq!(retained.manifest_sha256, manifest_sha);

        // Round-trip an inspect_vars on worker B to flush all prior messages and confirm ZERO
        // checkpoint_delete commands were sent to Colab B!
        session
            .worker
            .as_ref()
            .unwrap()
            .inspect_vars("flush-b")
            .unwrap();
        let ev_b = wrx_b.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(ev_b, WorkerEvent::Variables { .. }));
        let b_commands = fs::read_to_string(&log_b).unwrap_or_default();
        assert!(
            !b_commands.contains("checkpoint_delete"),
            "Colab B MUST NEVER receive checkpoint_delete belonging to Colab A: {b_commands}"
        );

        // Reattaching to Colab A dispatches the deferred remote delete to Colab A's worker,
        // while RETAINING the record in `unresolved_remote_capture_cleanups` until confirmation!
        let log_a2 = dir.path().join("worker_a2.log");
        let (worker_a2, wrx_a2) = make_logging_worker(&log_a2);
        session.backend = colab_a;
        session.worker_generation = 3;
        session.install_worker(worker_a2);
        assert!(
            session
                .unresolved_remote_capture_cleanups
                .contains_key(cp_id),
            "unresolved remote cleanup must be retained until a matching delete confirmation arrives"
        );
        let cleanup_req_id = session
            .in_flight_remote_capture_cleanups
            .keys()
            .next()
            .cloned()
            .expect("deferred cleanup must be tracked in flight");
        session
            .worker
            .as_ref()
            .unwrap()
            .inspect_vars("flush-a2")
            .unwrap();
        let ev_a2 = wrx_a2.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(ev_a2, WorkerEvent::Variables { .. }));
        let a2_commands = fs::read_to_string(&log_a2).unwrap_or_default();
        assert!(
            a2_commands.contains("checkpoint_delete") && a2_commands.contains(cp_id),
            "Colab A worker should receive deferred checkpoint_delete: {a2_commands}"
        );
        // Once worker A confirms deletion succeeded, the unresolved record is removed!
        session.on_worker(
            3,
            WorkerEvent::Checkpoint {
                request_id: cleanup_req_id,
                result: serde_json::json!({"checkpoint_id": cp_id}),
                error: None,
            },
        );
        assert!(
            session.unresolved_remote_capture_cleanups.is_empty(),
            "unresolved cleanup should clear once matching successful delete receipt arrives"
        );
    }

    #[test]
    fn failed_undo_restores_untouched_history_entry_so_retry_and_subsequent_undo_succeed() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());

        // Add A -> Add B -> Delete B
        let Reply::Cell(cell_a) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "a = 1".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        let Reply::Cell(cell_b) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "b = 2".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        session
            .request(
                Request::Delete {
                    cell: cell_b.id.clone(),
                    revision: 1,
                },
                "cli",
            )
            .unwrap();
        assert_eq!(session.notebook.cells.len(), 1);

        // Force recovery journal persistence failure by pointing recovery_path at a directory!
        let bad_recovery_dir = dir.path().join("recovery_is_a_dir");
        fs::create_dir_all(&bad_recovery_dir).unwrap();
        let good_recovery = session.recovery_path.clone();
        session.recovery_path = bad_recovery_dir;

        // First Undo MUST fail AND restore the exact untouched pre-bump history entry!
        assert!(
            session.request(Request::UndoStructure, "cli").is_err(),
            "undo should fail when journal persistence fails"
        );
        assert_eq!(session.notebook.cells.len(), 1);
        let restored_entry = session.undo_stack.back().expect("undo entry restored");
        assert_eq!(
            restored_entry.revisions.get(&cell_b.id).copied(),
            Some(1),
            "failed undo must NOT save bumped revision 2 into restored history entry"
        );

        // Restore working recovery path -> retry Undo (restores B at rev 2) -> Undo Add B (succeeds!)
        session.recovery_path = good_recovery;
        let Reply::Snapshot(after_retry) = session.request(Request::UndoStructure, "cli").unwrap()
        else {
            panic!();
        };
        assert_eq!(after_retry.cells.len(), 2);
        assert_eq!(after_retry.cells[1].id, cell_b.id);
        assert_eq!(after_retry.cells[1].revision, 2);

        let Reply::Snapshot(after_second_undo) =
            session.request(Request::UndoStructure, "cli").unwrap()
        else {
            panic!("subsequent undo of Add B MUST succeed after retrying failed undo");
        };
        assert_eq!(after_second_undo.cells.len(), 1);
        assert_eq!(after_second_undo.cells[0].id, cell_a.id);
    }

    #[test]
    fn checkpoint_timeout_shares_single_deadline_across_reconnect_and_replies_before_connection_closes()
     {
        use crate::branches::BranchRequest;

        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let nb_path = dir.path().join("cp_deadline.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx.clone());
        session.init_family().unwrap();

        let cp_id = "99999999999999999999999999999999";
        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/cp-deadline-rt".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: None,
        };
        session.backend = colab_backend.clone();
        let frozen_path = session.branch.dir_for_test().join(format!("{cp_id}.tb"));
        let mut frozen = session.notebook.clone();
        let ctx_hash = storage::write_notebook(&frozen_path, &mut frozen).unwrap();
        let family_path = session.branch.dir_for_test().join("family.json");
        let mut raw_family: Value = storage::read_optional(&family_path).unwrap().unwrap();
        let branch_id = raw_family["nodes"][0]["info"]["id"].clone();
        raw_family["points"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "info": {
                    "id": cp_id,
                    "branch": branch_id,
                    "cell": session.notebook.cells[0].id,
                    "run": "run-1",
                    "created_ms": 1,
                    "names": ["x"],
                    "size_bytes": 64,
                    "pinned": false,
                    "available": true,
                    "location": "Colab · T4",
                    "downloaded": false,
                    "colab": true
                },
                "manifest": "c".repeat(64),
                "context_hash": ctx_hash,
                "parent_hash": "b".repeat(64),
                "backend": colab_backend,
                "python": "/usr/bin/python3"
            }));
        storage::write_json(&family_path, &raw_family).unwrap();

        // Pre-spawn a silent mock worker (accepts checkpoint_delete without replying).
        let silent_worker_script = r#"
import json, os, socket, sys
with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}) + "\n").encode("utf-8"))
    with sock.makefile("rb") as ch:
        while ch.readline():
            pass
"#;
        let (wtx, wrx) = mpsc::channel();
        let silent_worker =
            Worker::start_with_script(&real_py, dir.path(), silent_worker_script, wtx).unwrap();

        // Open real connection with a generous checkpoint operation timeout (10s) to verify
        // deadline inheritance deterministically with zero scheduling race!
        let (client_sock, server_sock) = UnixStream::pair().unwrap();
        client_sock
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let conn_tx = tx.clone();
        let conn_thread = thread::spawn(move || {
            handle_connection_with_timeouts(
                server_sock,
                &conn_tx,
                ConnectionTimeoutOverrides {
                    checkpoint: Some(Duration::from_secs(10)),
                    ..ConnectionTimeoutOverrides::default()
                },
            )
        });
        let mut client_writer = client_sock.try_clone().unwrap();
        client::send(
            &mut client_writer,
            &Envelope {
                version: STREAM_PROTOCOL_VERSION,
                actor: "cli".into(),
                request: Request::Branch {
                    action: BranchRequest::DeleteCheckpoint {
                        checkpoint: cp_id.into(),
                    },
                },
            },
        )
        .unwrap();

        let Message::Request(_env, respond, _sent, operation_deadline) =
            rx.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("expected Branch request");
        };
        let op_deadline =
            operation_deadline.expect("checkpoint request must carry absolute deadline");

        // Reconnection completes within the generous shared budget -> RPC MUST inherit
        // `<= op_deadline` (NOT `Instant::now() + CHECKPOINT_TIMEOUT`)!
        session.finish_checkpoint_worker_reconnect(
            branches::PendingReconnectCheckpoint::Delete {
                checkpoint_id: cp_id.into(),
                runtime_name: "runtimes/cp-deadline-rt".into(),
                manifest: "c".repeat(64),
                py_hint: None,
                was_unresolved: false,
                op_id: None,
            },
            session.worker_generation,
            session.backend.clone(),
            op_deadline,
            branches::ReconnectWorkerOutcome::Ready {
                worker: Box::new(silent_worker),
                rx: wrx,
                restored: true,
            },
            None,
            respond,
        );
        let rpc = session
            .pending_worker_rpcs
            .values_mut()
            .next()
            .expect("delete RPC dispatched");
        assert!(
            rpc.deadline <= op_deadline,
            "reconnected checkpoint RPC MUST reuse the single shared operation deadline"
        );
        assert_eq!(rpc.deadline, op_deadline);

        // Deterministically advance past deadline (no sleep race!) and verify expire_worker_rpcs
        // delivers the unresolved warning BEFORE the CLI connection closes!
        rpc.deadline = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        assert!(session.expire_worker_rpcs());

        let mut reader = BufReader::new(client_sock);
        let reply: Reply = client::receive(&mut reader)
            .unwrap()
            .expect("CLI connection must receive timeout warning before closing");
        let Reply::Error { message, .. } = reply else {
            panic!("expected timeout error warning");
        };
        assert!(
            message.contains("unresolved deleting state") && message.contains("--prune"),
            "{message}"
        );
        conn_thread.join().unwrap().unwrap();

        // Separate deterministic expiration check: an already-expired deadline MUST refuse before
        // dispatching any RPC to the reconnected worker!
        session.worker.take();
        session.pending_worker_rpcs.clear();
        let (wtx2, wrx2) = mpsc::channel();
        let silent_worker2 =
            Worker::start_with_script(&real_py, dir.path(), silent_worker_script, wtx2).unwrap();
        let (exp_tx, exp_rx) = mpsc::sync_channel(1);
        let already_expired = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        session.finish_checkpoint_worker_reconnect(
            branches::PendingReconnectCheckpoint::Delete {
                checkpoint_id: cp_id.into(),
                runtime_name: "runtimes/cp-deadline-rt".into(),
                manifest: "c".repeat(64),
                py_hint: None,
                was_unresolved: false,
                op_id: None,
            },
            session.worker_generation,
            session.backend.clone(),
            already_expired,
            branches::ReconnectWorkerOutcome::Ready {
                worker: Box::new(silent_worker2),
                rx: wrx2,
                restored: true,
            },
            None,
            exp_tx,
        );
        assert!(
            session.pending_worker_rpcs.is_empty(),
            "already-expired reconnect must NOT dispatch a delete RPC"
        );
        let Reply::Error { code, message, .. } = exp_rx.recv().unwrap() else {
            panic!("expected timeout error for already-expired deadline");
        };
        assert_eq!(code, "unavailable");
        assert!(message.contains("timed out"), "{message}");
    }

    #[test]
    fn background_colab_release_blocks_reattach_at_admission_and_installation_until_finished() {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);

        let (release_started_tx, release_started_rx) = mpsc::channel::<()>();
        let (release_gate_tx, release_gate_rx) = mpsc::channel::<()>();
        let alloc = crate::colab::OwnedColabAllocation::new_with_hook(
            "runtimes/reattach-block-1",
            move |name| {
                let _ = release_started_tx.send(());
                let _ = release_gate_rx.recv();
                Ok(name.to_owned())
            },
        );
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        session.send_immediate_colab_timeout_and_spawn_release(
            "cli",
            "startup timed out",
            None,
            Some(alloc),
            resp_tx,
        );
        assert!(matches!(resp_rx.recv().unwrap(), Reply::Error { .. }));
        assert!(
            session
                .pending_release_runtimes
                .contains("runtimes/reattach-block-1")
        );

        // 1. Admission rejection (async path) even with un-normalized runtime name!
        let (adm_tx, adm_rx) = mpsc::sync_channel(1);
        let deferred = session.try_defer_async_request(
            &Request::SwitchBackend {
                target: crate::colab::KernelTarget::ColabExisting {
                    runtime_name: "reattach-block-1".into(),
                },
            },
            "cli",
            adm_tx,
            None,
        );
        assert!(deferred.is_none());
        let Reply::Error { code, message, .. } = adm_rx.recv().unwrap() else {
            panic!("expected conflict rejecting reattach during background release");
        };
        assert_eq!(code, "conflict");
        assert!(
            message.contains("runtimes/reattach-block-1") && message.contains("being released"),
            "{message}"
        );

        // 2. Admission rejection (sync path).
        let sync_err = session
            .switch_backend(
                crate::colab::KernelTarget::ColabExisting {
                    runtime_name: "reattach-block-1".into(),
                },
                "cli",
            )
            .unwrap_err();
        assert_eq!(sync_err.code, "conflict");

        // 3. Installation rejection in `AsyncResult::BackendSwitched`!
        let ready_script = r#"
import json, os, socket, sys
with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}) + "\n").encode("utf-8"))
    with sock.makefile("rb") as ch:
        ch.readline()
"#;
        let (wtx, wrx) = mpsc::channel();
        let worker = Worker::start_with_script(&real_py, dir.path(), ready_script, wtx).unwrap();
        let (inst_tx, inst_rx) = mpsc::sync_channel(1);
        session.on_async(AsyncResult::BackendSwitched {
            actor: "cli".into(),
            deadline: Instant::now() + Duration::from_secs(60),
            result: Ok(PreparedBackendSwitch {
                backend: crate::colab::KernelBackend::Colab {
                    runtime_name: "runtimes/reattach-block-1".into(),
                    variant: "VARIANT_GPU".into(),
                    accelerator: "T4".into(),
                    shape: "SHAPE_STANDARD".into(),
                    label: "Colab · T4".into(),
                    kernel_id: None,
                },
                worker,
                rx: wrx,
                allocation: None,
                discovered_python: None,
            }),
            deferred_cleanup: None,
            respond: inst_tx,
        });
        let Reply::Error { code, message, .. } = inst_rx.recv().unwrap() else {
            panic!("expected installation conflict while runtime is undergoing release");
        };
        assert_eq!(code, "conflict");
        assert!(message.contains("being released"), "{message}");
        assert_eq!(session.backend, crate::colab::KernelBackend::Local);
        assert!(session.worker.is_none());

        // 4. Finish background release -> entry is removed ONLY once `ColabReleaseFinished` arrives!
        release_started_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        release_gate_tx.send(()).unwrap();
        let Message::Async(res) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!("expected ColabReleaseFinished");
        };
        session.on_async(*res);
        assert!(
            !session
                .pending_release_runtimes
                .contains("runtimes/reattach-block-1"),
            "pending_release_runtimes entry must clear when background release completes"
        );
        session.join_background_tasks();
    }

    #[test]
    fn drive_pull_pre_replace_failure_on_identical_ipynb_preserves_unsaved_cells_and_undo_history()
    {
        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("identical_pre_err.ipynb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);

        // Make unsaved in-memory edit (adds a second cell and pushes an undo entry!).
        session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "y = 'unsaved'".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap();
        assert_eq!(session.notebook.cells.len(), 2);
        assert!(!session.undo_stack.is_empty());

        // Stage a Drive pull whose remote `.ipynb` has IDENTICAL bytes to the saved disk file!
        let remote_identical = Notebook {
            cells: vec![initial.cells[0].clone()],
            ..Notebook::default()
        };
        let staged =
            crate::drive::test_stage_drive_pull(&nb_path, &remote_identical, "rev-same").unwrap();
        let abs_nb = storage::absolute(&nb_path).unwrap();
        // Inject a PRE-persist atomic write failure (temp file never replaced target!).
        storage::inject_pre_persist_write_fault(abs_nb);

        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        session.drive_sync_in_flight = true;
        session.on_async(AsyncResult::DrivePull {
            actor: "cli".into(),
            path: nb_path,
            discard_local: true,
            expected_revision: session.revision,
            expected_file_hash: session.file_hash.clone(),
            expected_draft_generation: session.draft_generation,
            result: Ok(staged),
            respond: resp_tx,
        });

        let reply = resp_rx.recv().unwrap();
        assert!(
            matches!(reply, Reply::Error { .. }),
            "pre-replace failure must return plain Reply::Error, NEVER DriveSyncCommittedWithError: {reply:?}"
        );
        // Unsaved cells and undo history MUST remain completely intact!
        assert_eq!(session.notebook.cells.len(), 2);
        assert_eq!(session.notebook.cells[1].source, "y = 'unsaved'");
        assert!(
            !session.undo_stack.is_empty(),
            "pre-replace failure must NOT wipe undo history"
        );
    }

    #[test]
    fn structural_undo_translates_matching_fresh_result_revision_and_preserves_stale() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = dummy_session(dir.path());

        // Cell A: fresh result (`result_revision == source_revision == 1`).
        let Reply::Cell(cell_a) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "a = 10".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        session.notebook.cells[0].set_result_revision(1);
        session.results.insert(cell_a.id.clone(), 1);

        // Cell B: genuinely stale result (`result_revision == 1 < source_revision == 2`).
        let Reply::Cell(cell_b) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "b = 1".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        session.notebook.cells[1].set_result_revision(1);
        session.results.insert(cell_b.id.clone(), 1);
        session
            .request(
                Request::Edit {
                    cell: cell_b.id.clone(),
                    revision: 1,
                    source: "b = 2".into(),
                    run: None,
                },
                "cli",
            )
            .unwrap();
        assert_eq!(session.revisions[&cell_b.id], 2);
        assert_eq!(session.notebook.cells[1].result_revision(), Some(1));
        assert_eq!(session.results.get(&cell_b.id).copied(), Some(1));

        // Delete both cells as one block, then Undo -> revisions advance monotonically!
        session
            .request(
                Request::CellBlock {
                    cells: vec![(cell_a.id.clone(), 1), (cell_b.id.clone(), 2)],
                    operation: BlockAction::Delete,
                },
                "cli",
            )
            .unwrap();
        assert!(session.notebook.cells.is_empty());

        session.request(Request::UndoStructure, "cli").unwrap();
        assert_eq!(session.notebook.cells.len(), 2);

        // Cell A (fresh): rev bumped 1 -> 2, AND both stored metadata AND live results translate to 2!
        let restored_a = &session.notebook.cells[0];
        assert_eq!(restored_a.id, cell_a.id);
        assert_eq!(session.revisions[&cell_a.id], 2);
        assert_eq!(restored_a.source_revision(), 2);
        assert_eq!(restored_a.result_revision(), Some(2));
        assert_eq!(session.results.get(&cell_a.id).copied(), Some(2));
        let state_a = session.cell_state(restored_a);
        assert_eq!(state_a.revision, 2);
        assert_eq!(state_a.result_revision, Some(2));

        // Cell B (genuinely stale): rev bumped 2 -> 3, AND result_revision MUST remain 1!
        let restored_b = &session.notebook.cells[1];
        assert_eq!(restored_b.id, cell_b.id);
        assert_eq!(session.revisions[&cell_b.id], 3);
        assert_eq!(restored_b.source_revision(), 3);
        assert_eq!(restored_b.result_revision(), Some(1));
        assert_eq!(session.results.get(&cell_b.id).copied(), Some(1));
        let state_b = session.cell_state(restored_b);
        assert_eq!(state_b.revision, 3);
        assert_eq!(state_b.result_revision, Some(1));

        // Redo Delete -> Undo again -> Cell A advances to rev 3 with fresh result_revision 3,
        // while Cell B advances to rev 4 and keeps stale result_revision 1!
        session.request(Request::RedoStructure, "cli").unwrap();
        session.request(Request::UndoStructure, "cli").unwrap();
        assert_eq!(session.revisions[&cell_a.id], 3);
        assert_eq!(session.notebook.cells[0].result_revision(), Some(3));
        assert_eq!(session.results.get(&cell_a.id).copied(), Some(3));
        assert_eq!(session.revisions[&cell_b.id], 4);
        assert_eq!(session.notebook.cells[1].result_revision(), Some(1));
        assert_eq!(session.results.get(&cell_b.id).copied(), Some(1));
    }

    #[test]
    fn catalog_unreadable_after_confirmed_remote_delete_keeps_checkpoint_blocked_until_pruned() {
        use crate::branches::BranchRequest;

        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("catalog_unreadable_del.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);
        session.init_family().unwrap();

        let cp_id = "66666666666666666666666666666666";
        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/cat-unreadable".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: Some("k-cat".into()),
        };
        session.backend = colab_backend.clone();
        let frozen_path = session.branch.dir_for_test().join(format!("{cp_id}.tb"));
        let mut frozen = session.notebook.clone();
        let ctx_hash = storage::write_notebook(&frozen_path, &mut frozen).unwrap();
        let family_path = session.branch.dir_for_test().join("family.json");
        let mut raw_family: Value = storage::read_optional(&family_path).unwrap().unwrap();
        let branch_id = raw_family["nodes"][0]["info"]["id"].clone();
        raw_family["points"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "info": {
                    "id": cp_id,
                    "branch": branch_id,
                    "cell": session.notebook.cells[0].id,
                    "run": "run-1",
                    "created_ms": 1,
                    "names": ["x"],
                    "size_bytes": 64,
                    "pinned": false,
                    "available": true,
                    "location": "Colab · T4",
                    "downloaded": false,
                    "colab": true
                },
                "manifest": "d".repeat(64),
                "context_hash": ctx_hash,
                "parent_hash": "e".repeat(64),
                "backend": colab_backend,
                "python": "/usr/bin/python3",
                "pending_op": {
                    "kind": "deleting",
                    "session": session.config.id,
                    "unresolved": false
                }
            }));
        storage::write_json(&family_path, &raw_family).unwrap();
        let valid_family_without_unresolved = fs::read(&family_path).unwrap();

        // Corrupt catalog so BOTH `commit_delete` AND its immediate reconciliation fail to read it!
        fs::write(&family_path, b"{corrupt-json").unwrap();
        let reply = session.finish_async_delete(
            cp_id,
            serde_json::json!({"checkpoint_id": cp_id}),
            None,
            None,
        );
        assert!(
            matches!(reply, Reply::Error { .. }),
            "unreadable catalog during commit_delete must return error: {reply:?}"
        );

        // Catalog recovers WITHOUT `unresolved: true` on disk yet!
        fs::write(&family_path, &valid_family_without_unresolved).unwrap();

        // 1. `available` MUST report false (checked against in-memory `unresolved_deletes`)!
        let state = session.branch_state(false).unwrap();
        let cp_info = state
            .checkpoints
            .iter()
            .find(|c| c.id == cp_id)
            .expect("checkpoint still in catalog");
        assert!(
            !cp_info.available,
            "checkpoint must remain unavailable while in unresolved_deletes"
        );

        // 2. `PinCheckpoint` MUST be refused AND persist `unresolved: true` once catalog is readable!
        let pin_err = session
            .branch_action(
                BranchRequest::PinCheckpoint {
                    checkpoint: cp_id.into(),
                    pinned: true,
                },
                "cli",
            )
            .unwrap_err();
        assert!(
            pin_err.message.contains("being deleted"),
            "pin must be blocked: {}",
            pin_err.message
        );

        // Verify `unresolved: true` was persisted to `family.json` as soon as catalog access returned!
        let persisted: Value = storage::read_optional(&family_path).unwrap().unwrap();
        assert_eq!(
            persisted["points"][0]["pending_op"]["unresolved"],
            serde_json::json!(true),
            "unresolved: true must be persisted once catalog access returns: {persisted}"
        );

        // 3. `CreateBranch` MUST also be refused!
        let branch_err = session
            .branch_action(
                BranchRequest::CreateBranch {
                    checkpoint: cp_id.into(),
                    name: "should-fail".into(),
                },
                "cli",
            )
            .unwrap_err();
        assert!(
            branch_err.message.contains("unavailable"),
            "branch must be blocked: {}",
            branch_err.message
        );

        // 4. Even after reopening a fresh session (no in-memory set), persisted `unresolved: true`
        // STILL blocks `pin` and `branch`!
        let (tx2, _rx2) = mpsc::channel();
        let mut reopened = dummy_session_with(dir.path(), Some(nb_path), tx2);
        assert!(
            reopened
                .branch_action(
                    BranchRequest::PinCheckpoint {
                        checkpoint: cp_id.into(),
                        pinned: true,
                    },
                    "cli",
                )
                .is_err()
        );
        assert!(
            reopened
                .branch_action(
                    BranchRequest::CreateBranch {
                        checkpoint: cp_id.into(),
                        name: "still-blocked".into(),
                    },
                    "cli",
                )
                .is_err()
        );

        // 5. Explicit `--prune` (`PruneCheckpoint`) resolves the unresolved deletion cleanly!
        let Reply::Branch(pruned_state) = reopened
            .branch_action(
                BranchRequest::PruneCheckpoint {
                    checkpoint: cp_id.into(),
                },
                "cli",
            )
            .unwrap()
        else {
            panic!("expected Branch reply after prune");
        };
        assert!(
            pruned_state.checkpoints.is_empty(),
            "explicit --prune must remove unresolved deleted checkpoint"
        );
    }

    #[test]
    fn failed_prune_write_preserves_in_memory_unresolved_delete_lock() {
        use crate::branches::BranchRequest;

        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("failed_prune_write.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
        session.init_family().unwrap();

        let cp_id = "67777777777777777777777777777777";
        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/prune-fail-rt".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: Some("k-pf".into()),
        };
        session.backend = colab_backend.clone();
        let frozen_path = session.branch.dir_for_test().join(format!("{cp_id}.tb"));
        let mut frozen = session.notebook.clone();
        let ctx_hash = storage::write_notebook(&frozen_path, &mut frozen).unwrap();
        let family_path = session.branch.dir_for_test().join("family.json");
        let mut raw_family: Value = storage::read_optional(&family_path).unwrap().unwrap();
        let branch_id = raw_family["nodes"][0]["info"]["id"].clone();
        raw_family["points"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "info": {
                    "id": cp_id,
                    "branch": branch_id,
                    "cell": session.notebook.cells[0].id,
                    "run": "run-1",
                    "created_ms": 1,
                    "names": ["x"],
                    "size_bytes": 64,
                    "pinned": false,
                    "available": true,
                    "location": "Colab · T4",
                    "downloaded": false,
                    "colab": true
                },
                "manifest": "f".repeat(64),
                "context_hash": ctx_hash,
                "parent_hash": "0".repeat(64),
                "backend": colab_backend,
                "python": "/usr/bin/python3",
                "pending_op": {
                    "kind": "deleting",
                    "session": session.config.id,
                    "unresolved": false
                }
            }));
        storage::write_json(&family_path, &raw_family).unwrap();
        let valid_family_without_unresolved = fs::read(&family_path).unwrap();

        // Simulate unreadable catalog during confirmed remote delete completion so `cp_id` is
        // tracked ONLY in-memory in `unresolved_deletes` (not yet `unresolved: true` on disk).
        fs::write(&family_path, b"{corrupt").unwrap();
        let reply = session.finish_async_delete(
            cp_id,
            serde_json::json!({"checkpoint_id": cp_id}),
            None,
            None,
        );
        assert!(matches!(reply, Reply::Error { .. }));

        // Catalog becomes readable (still without `unresolved: true`), but `write(&family)` fails
        // during `prune_point`!
        fs::write(&family_path, &valid_family_without_unresolved).unwrap();
        storage::inject_pre_persist_write_fault(family_path.clone());
        let prune_err = session.prune_point(cp_id).unwrap_err();
        assert!(
            prune_err.message.contains("simulated pre-persist"),
            "{}",
            prune_err.message
        );

        // In-memory `unresolved_deletes` MUST still contain `cp_id`, keeping `pin` and `branch`
        // blocked even though `family.json` on disk did not yet have `unresolved: true`!
        let on_disk_before_pin: Value = storage::read_optional(&family_path).unwrap().unwrap();
        assert_eq!(
            on_disk_before_pin["points"][0]["pending_op"]["unresolved"],
            serde_json::json!(false)
        );
        let pin_err = session
            .branch_action(
                BranchRequest::PinCheckpoint {
                    checkpoint: cp_id.into(),
                    pinned: true,
                },
                "cli",
            )
            .unwrap_err();
        assert!(
            pin_err.message.contains("being deleted"),
            "pin must stay blocked after failed prune write: {}",
            pin_err.message
        );
        // And `branch_action` persisted `unresolved: true` once catalog writes succeeded!
        let persisted: Value = storage::read_optional(&family_path).unwrap().unwrap();
        assert_eq!(
            persisted["points"][0]["pending_op"]["unresolved"],
            serde_json::json!(true)
        );

        // A subsequent writable `--prune` succeeds and removes the checkpoint cleanly.
        let Reply::Branch(pruned) = session
            .branch_action(
                BranchRequest::PruneCheckpoint {
                    checkpoint: cp_id.into(),
                },
                "cli",
            )
            .unwrap()
        else {
            panic!("expected Branch reply");
        };
        assert!(pruned.checkpoints.is_empty());
    }

    #[test]
    fn retiring_worker_late_capture_preserved_in_both_exit_and_forwarder_orders() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);
        session.init_family().unwrap();

        let colab_a = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/order-colab-a".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: Some("k-a".into()),
        };
        let colab_b = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/order-colab-b".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: Some("k-b".into()),
        };
        session.backend = colab_b;
        session.worker_generation = 10;

        // Order 1: `OldWorkerExited` arrives BEFORE queued late capture + `WorkerForwarderClosed`!
        let cp_1 = "71111111111111111111111111111111";
        let manifest_1 = "1".repeat(64);
        session.expired_checkpoints.insert(
            "late-cap-order-1".into(),
            ExpiredCheckpointOp::Capture {
                checkpoint_id: cp_1.into(),
                backend: colab_a.clone(),
                runtime_name: Some("runtimes/order-colab-a".into()),
                worker_generation: 1,
                late_manifest_sha256: None,
            },
        );
        session.active_worker_forwarders.insert(1);
        session.retiring_workers.insert(
            1,
            RetiringWorkerState {
                process_exited: false,
                forwarder_closed: false,
            },
        );

        // OldWorkerExited arrives FIRST while forwarder still has queued late capture!
        session.on_async(AsyncResult::OldWorkerExited { generation: 1 });
        assert!(
            session.retiring_workers.contains_key(&1),
            "must NOT finish retirement before forwarder closes"
        );
        assert!(
            session.expired_checkpoints.contains_key("late-cap-order-1"),
            "must NOT clear expired capture record before queued late capture arrives"
        );

        // Queued late capture now arrives from forwarding thread!
        session.on_worker(
            1,
            WorkerEvent::Checkpoint {
                request_id: "late-cap-order-1".into(),
                result: serde_json::json!({
                    "checkpoint_id": cp_1,
                    "manifest_sha256": manifest_1,
                }),
                error: None,
            },
        );
        assert!(session.expired_checkpoints.contains_key("late-cap-order-1"));

        // Forwarding thread finishes draining and sends WorkerForwarderClosed!
        session.on_async(AsyncResult::WorkerForwarderClosed { generation: 1 });
        assert!(!session.retiring_workers.contains_key(&1));
        assert!(!session.expired_checkpoints.contains_key("late-cap-order-1"));
        let retained_1 = session
            .unresolved_remote_capture_cleanups
            .get(cp_1)
            .expect("late capture from Order 1 MUST record unresolved Colab cleanup (no leak!)");
        assert_eq!(retained_1.runtime_name, "runtimes/order-colab-a");
        assert_eq!(retained_1.manifest_sha256, manifest_1);

        // Order 2: Late capture + `WorkerForwarderClosed` arrive BEFORE `OldWorkerExited`!
        let cp_2 = "72222222222222222222222222222222";
        let manifest_2 = "2".repeat(64);
        session.expired_checkpoints.insert(
            "late-cap-order-2".into(),
            ExpiredCheckpointOp::Capture {
                checkpoint_id: cp_2.into(),
                backend: colab_a,
                runtime_name: Some("runtimes/order-colab-a".into()),
                worker_generation: 2,
                late_manifest_sha256: None,
            },
        );
        session.active_worker_forwarders.insert(2);
        session.retiring_workers.insert(
            2,
            RetiringWorkerState {
                process_exited: false,
                forwarder_closed: false,
            },
        );

        session.on_worker(
            2,
            WorkerEvent::Checkpoint {
                request_id: "late-cap-order-2".into(),
                result: serde_json::json!({
                    "checkpoint_id": cp_2,
                    "manifest_sha256": manifest_2,
                }),
                error: None,
            },
        );
        session.on_async(AsyncResult::WorkerForwarderClosed { generation: 2 });
        assert!(
            session.retiring_workers.contains_key(&2),
            "must wait for OldWorkerExited before reconciling"
        );
        assert!(session.expired_checkpoints.contains_key("late-cap-order-2"));

        session.on_async(AsyncResult::OldWorkerExited { generation: 2 });
        assert!(!session.retiring_workers.contains_key(&2));
        assert!(session.expired_checkpoints.is_empty());
        let retained_2 = session
            .unresolved_remote_capture_cleanups
            .get(cp_2)
            .expect("late capture from Order 2 MUST record unresolved Colab cleanup");
        assert_eq!(retained_2.runtime_name, "runtimes/order-colab-a");
        assert_eq!(retained_2.manifest_sha256, manifest_2);
    }

    #[test]
    fn unresolved_remote_capture_cleanup_retained_on_error_timeout_and_disconnect_until_confirmed()
    {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);
        session.init_family().unwrap();

        let cp_id = "73333333333333333333333333333333";
        let manifest_sha = "3".repeat(64);
        let colab_a = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/cleanup-confirm-a".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: Some("k-a".into()),
        };
        let silent_script = r#"
import json, os, socket, sys
with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}) + "\n").encode("utf-8"))
    with sock.makefile("rb") as ch:
        while ch.readline():
            pass
"#;
        let spawn_silent = || {
            let (wtx, _wrx) = mpsc::channel();
            Worker::start_with_script(&real_py, dir.path(), silent_script, wtx).unwrap()
        };

        session.backend = colab_a;
        session.unresolved_remote_capture_cleanups.insert(
            cp_id.into(),
            UnresolvedRemoteCaptureCleanup {
                checkpoint_id: cp_id.into(),
                runtime_name: "runtimes/cleanup-confirm-a".into(),
                manifest_sha256: manifest_sha.clone(),
            },
        );

        // Attach worker gen 1 -> dispatches remote delete while RETAINING unresolved record!
        session.worker_generation = 1;
        session.install_worker(spawn_silent());
        assert!(
            session
                .unresolved_remote_capture_cleanups
                .contains_key(cp_id)
        );
        let req_1 = session
            .in_flight_remote_capture_cleanups
            .keys()
            .next()
            .cloned()
            .expect("cleanup tracked in flight");

        // 1. Worker returns error -> unresolved record MUST stay retained!
        session.on_worker(
            1,
            WorkerEvent::Checkpoint {
                request_id: req_1,
                result: serde_json::json!({}),
                error: Some("Colab delete failed: transient 503".into()),
            },
        );
        assert!(session.in_flight_remote_capture_cleanups.is_empty());
        assert!(
            session
                .unresolved_remote_capture_cleanups
                .contains_key(cp_id),
            "worker error must retain unresolved cleanup record"
        );

        // 2. Re-dispatch and simulate timeout -> unresolved record MUST stay retained!
        assert!(session.dispatch_remote_capture_cleanup(
            cp_id,
            "runtimes/cleanup-confirm-a",
            &manifest_sha,
        ));
        for entry in session.in_flight_remote_capture_cleanups.values_mut() {
            entry.deadline = Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now);
        }
        assert!(session.expire_worker_rpcs());
        assert!(session.in_flight_remote_capture_cleanups.is_empty());
        assert!(
            session
                .unresolved_remote_capture_cleanups
                .contains_key(cp_id),
            "timeout must retain unresolved cleanup record"
        );

        // 3. Re-dispatch and simulate worker disconnect -> unresolved record MUST stay retained!
        assert!(session.dispatch_remote_capture_cleanup(
            cp_id,
            "runtimes/cleanup-confirm-a",
            &manifest_sha,
        ));
        assert_eq!(session.in_flight_remote_capture_cleanups.len(), 1);
        session.on_worker(1, WorkerEvent::Disconnected("worker died".into()));
        assert!(session.in_flight_remote_capture_cleanups.is_empty());
        assert!(
            session
                .unresolved_remote_capture_cleanups
                .contains_key(cp_id),
            "worker disconnect must retain unresolved cleanup record"
        );

        // 4. Reattach worker gen 2 -> re-dispatches; matching successful receipt clears record!
        session.worker_generation = 2;
        session.install_worker(spawn_silent());
        assert!(
            session
                .unresolved_remote_capture_cleanups
                .contains_key(cp_id)
        );
        let req_4 = session
            .in_flight_remote_capture_cleanups
            .keys()
            .next()
            .cloned()
            .expect("reattached worker must re-dispatch retained cleanup");
        session.on_worker(
            2,
            WorkerEvent::Checkpoint {
                request_id: req_4,
                result: serde_json::json!({"checkpoint_id": cp_id}),
                error: None,
            },
        );
        assert!(session.in_flight_remote_capture_cleanups.is_empty());
        assert!(
            session.unresolved_remote_capture_cleanups.is_empty(),
            "matching successful delete receipt must remove unresolved cleanup record"
        );
    }

    #[test]
    fn failed_child_branch_checkpoint_restore_replies_immediately_before_slow_worker_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);
        session.init_family().unwrap();

        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/slow-shutdown-rt".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: Some("k-slow".into()),
        };
        session.backend = colab_backend.clone();

        // Worker sleeps 1.5s AFTER socket close before exiting, simulating a slow Colab worker
        // graceful shutdown (up to 40s in production!).
        let slow_shutdown_script = r#"
import json, os, socket, sys, time
with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}) + "\n").encode("utf-8"))
    with sock.makefile("rb") as ch:
        while ch.readline():
            pass
time.sleep(1.5)
"#;
        let (wtx, _wrx) = mpsc::channel();
        let mut slow_worker =
            Worker::start_with_script(&real_py, dir.path(), slow_shutdown_script, wtx).unwrap();
        slow_worker.set_shutdown_timeout_for_test(Duration::from_secs(4));

        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        let started = Instant::now();
        session.finish_checkpoint_worker_reconnect(
            branches::PendingReconnectCheckpoint::Delete {
                checkpoint_id: "74444444444444444444444444444444".into(),
                runtime_name: "runtimes/slow-shutdown-rt".into(),
                manifest: "4".repeat(64),
                py_hint: None,
                was_unresolved: false,
                op_id: None,
            },
            session.worker_generation,
            colab_backend,
            Instant::now() + Duration::from_secs(5),
            branches::ReconnectWorkerOutcome::RestoreFailed {
                error: anyhow::anyhow!("restore timed out at 355s"),
                worker: Some(Box::new(slow_worker)),
            },
            None,
            resp_tx,
        );
        let reply = resp_rx
            .recv_timeout(Duration::from_millis(500))
            .expect("failure reply must arrive immediately without waiting on worker shutdown");
        let elapsed = started.elapsed();
        assert!(
            matches!(reply, Reply::Error { .. }),
            "expected error reply: {reply:?}"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "failure reply blocked on slow worker shutdown for {elapsed:?}"
        );
        assert!(
            !session.background_release_tasks.is_empty(),
            "failed worker shutdown must be tracked in background_release_tasks"
        );
        session.join_background_tasks();
    }

    #[test]
    fn expired_direct_checkpoint_delete_never_mutates_catalog_or_transmits_delete_command() {
        use crate::branches::BranchRequest;

        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let (tx, _rx) = mpsc::channel();
        let nb_path = dir.path().join("expired_direct_del.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
        session.init_family().unwrap();

        let cp_id = "75555555555555555555555555555555";
        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/expired-direct-del".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: Some("k-exp-del".into()),
        };
        session.backend = colab_backend.clone();
        let frozen_path = session.branch.dir_for_test().join(format!("{cp_id}.tb"));
        let mut frozen = session.notebook.clone();
        let ctx_hash = storage::write_notebook(&frozen_path, &mut frozen).unwrap();
        let family_path = session.branch.dir_for_test().join("family.json");
        let mut raw_family: Value = storage::read_optional(&family_path).unwrap().unwrap();
        let branch_id = raw_family["nodes"][0]["info"]["id"].clone();
        raw_family["points"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "info": {
                    "id": cp_id,
                    "branch": branch_id,
                    "cell": session.notebook.cells[0].id,
                    "run": "run-1",
                    "created_ms": 1,
                    "names": ["x"],
                    "size_bytes": 64,
                    "pinned": false,
                    "available": true,
                    "location": "Colab · T4",
                    "downloaded": false,
                    "colab": true
                },
                "manifest": "5".repeat(64),
                "context_hash": ctx_hash,
                "parent_hash": "6".repeat(64),
                "backend": colab_backend,
                "python": "/usr/bin/python3"
            }));
        storage::write_json(&family_path, &raw_family).unwrap();

        let log_path = dir.path().join("worker_cmds.log");
        let script = format!(
            r#"
import json, os, socket, sys
def send(sock, payload):
    sock.sendall((json.dumps(payload) + "\n").encode("utf-8"))
with socket.socket(fileno=int(sys.argv[1])) as sock:
    send(sock, {{"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}})
    with sock.makefile("rb") as ch:
        while line := ch.readline():
            msg = json.loads(line)
            with open(r"{}", "a") as fh:
                fh.write(json.dumps(msg) + "\n")
            if msg.get("command") == "inspect_vars":
                send(sock, {{"event": "variables", "request_id": msg["request_id"], "variables": []}})
"#,
            log_path.display()
        );
        let (wtx, wrx) = mpsc::channel();
        let worker = Worker::start_with_script(&real_py, dir.path(), &script, wtx).unwrap();
        session.worker_generation = 1;
        session.install_worker(worker);

        // Case 1: Hold `family.lock` past the operation deadline!
        let lock_path = session.branch.dir_for_test().join("family.lock");
        let held_lock = storage::lock(&lock_path).unwrap();
        let lock_deadline = Instant::now() + Duration::from_millis(60);
        let err = session
            .start_deferred_branch_op(
                &BranchRequest::DeleteCheckpoint {
                    checkpoint: cp_id.into(),
                },
                "cli",
                lock_deadline,
            )
            .err()
            .expect("held lock past deadline must time out");
        assert_eq!(err.code, "unavailable");
        assert!(err.message.contains("timed out"), "{}", err.message);
        drop(held_lock);

        // Case 2: Already-expired deadline when lock is free!
        let past_deadline = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        let err2 = session
            .start_deferred_branch_op(
                &BranchRequest::DeleteCheckpoint {
                    checkpoint: cp_id.into(),
                },
                "cli",
                past_deadline,
            )
            .err()
            .expect("already-expired direct delete must fail without transmitting");
        assert_eq!(err2.code, "unavailable");

        // Flush worker and verify ZERO destructive `checkpoint_delete` command was sent!
        session
            .worker
            .as_ref()
            .unwrap()
            .inspect_vars("flush-del-check")
            .unwrap();
        let ev = wrx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(ev, WorkerEvent::Variables { .. }));
        let cmds = fs::read_to_string(&log_path).unwrap_or_default();
        assert!(
            !cmds.contains("checkpoint_delete"),
            "expired direct delete MUST NOT transmit checkpoint_delete: {cmds}"
        );
        // Catalog MUST remain unmutated (checkpoint still exists with no pending_op)!
        let family_after: Value = storage::read_optional(&family_path).unwrap().unwrap();
        assert_eq!(family_after["points"][0]["info"]["id"], cp_id);
        assert!(
            family_after["points"][0].get("pending_op").is_none()
                || family_after["points"][0]["pending_op"].is_null(),
            "expired direct delete must not mutate catalog: {family_after}"
        );
    }

    #[test]
    fn drive_pull_preserves_committed_replacement_on_dir_fsync_plus_verify_read_error_and_handles_external_write()
     {
        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("double_io_pull.ipynb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 'stale_pre_pull'".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);

        // Case 1: persist(path) succeeds (replaced == true), then parent-dir sync_all fails,
        // AND the immediate verification read ALSO fails with an I/O error!
        let remote_v2 = Notebook {
            cells: vec![StoredCell::new("z = 'committed_from_drive'".into())],
            ..Notebook::default()
        };
        let staged =
            crate::drive::test_stage_drive_pull(&nb_path, &remote_v2, "rev-double-io").unwrap();
        let abs_nb = storage::absolute(&nb_path).unwrap();
        storage::inject_post_persist_sync_fault(abs_nb.clone());
        crate::drive::inject_post_replace_verify_read_fault(abs_nb.clone());

        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        session.drive_sync_in_flight = true;
        session.on_async(AsyncResult::DrivePull {
            actor: "cli".into(),
            path: nb_path.clone(),
            discard_local: true,
            expected_revision: session.revision,
            expected_file_hash: session.file_hash.clone(),
            expected_draft_generation: session.draft_generation,
            result: Ok(staged),
            respond: resp_tx,
        });

        let reply = resp_rx.recv().unwrap();
        let Reply::DriveSyncCommittedWithError { outcome, message } = reply else {
            panic!(
                "expected DriveSyncCommittedWithError on dir-fsync + verify-read failure, got {reply:?}"
            );
        };
        assert!(!outcome.conflict);
        assert!(
            message.contains("verification read after atomic replace also failed"),
            "expected verification read error detail in message: {message}"
        );
        // Session MUST reload the committed Drive notebook (NEVER retain stale pre-pull state)!
        assert_eq!(session.notebook.cells.len(), 1);
        assert_eq!(
            session.notebook.cells[0].source,
            "z = 'committed_from_drive'"
        );
        let (_, disk_sha) = storage::read_notebook(&nb_path).unwrap();
        assert_eq!(session.file_hash.as_deref(), Some(disk_sha.as_str()));

        // Case 2: persist(path) succeeds, dir-fsync fails, AND an external concurrent write
        // changes the file on disk before verification read -> report external-write conflict
        // and resynchronize to the latest on-disk notebook!
        let remote_v3 = Notebook {
            cells: vec![StoredCell::new("z = 'drive_v3'".into())],
            ..Notebook::default()
        };
        let staged_v3 =
            crate::drive::test_stage_drive_pull(&nb_path, &remote_v3, "rev-ext-conflict").unwrap();
        let mut external_nb = Notebook {
            cells: vec![StoredCell::new("w = 'external_concurrent_write'".into())],
            ..Notebook::default()
        };
        let external_bytes = storage::notebook_bytes_for_path(&abs_nb, &mut external_nb).unwrap();
        let external_sha = storage::digest(&external_bytes);

        storage::inject_post_persist_sync_fault(abs_nb.clone());
        crate::drive::inject_post_replace_external_write(abs_nb, external_bytes);

        let (resp_tx2, resp_rx2) = mpsc::sync_channel(1);
        session.drive_sync_in_flight = true;
        session.on_async(AsyncResult::DrivePull {
            actor: "cli".into(),
            path: nb_path,
            discard_local: true,
            expected_revision: session.revision,
            expected_file_hash: session.file_hash.clone(),
            expected_draft_generation: session.draft_generation,
            result: Ok(staged_v3),
            respond: resp_tx2,
        });

        let reply2 = resp_rx2.recv().unwrap();
        let Reply::DriveSyncCommittedWithError {
            outcome: outcome2,
            message: message2,
        } = reply2
        else {
            panic!(
                "expected DriveSyncCommittedWithError on external write conflict, got {reply2:?}"
            );
        };
        assert!(
            outcome2.conflict,
            "external concurrent write must flag conflict"
        );
        assert_eq!(outcome2.drive.state, crate::drive::DriveSyncState::Conflict);
        assert!(
            message2.contains("external concurrent write"),
            "expected external concurrent write notice: {message2}"
        );
        assert_eq!(
            session.notebook.cells[0].source,
            "w = 'external_concurrent_write'"
        );
        assert_eq!(session.file_hash.as_deref(), Some(external_sha.as_str()));
    }

    #[test]
    fn malformed_colab_allocation_routes_through_shared_cleanup_handler() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();

        let make_mock_python = |script_name: &str,
                                runtime_name: &str,
                                created: bool,
                                delete_log: &Path|
         -> PathBuf {
            let py_script = dir.path().join(format!("{script_name}.py"));
            let created_py = if created { "True" } else { "False" };
            let py_body = format!(
                r#"import json, sys
req = json.loads(sys.stdin.read())
action = req.get("action")
if action == "create_runtime":
    print(json.dumps({{"ok": True, "data": {{"runtime": {{"name": "{runtime_name}", "version": 1}}, "created": {created_py}}}}}))
elif action == "delete_runtime":
    with open(r"{delete_log}", "a") as fh:
        fh.write(json.dumps(req) + "\n")
    print(json.dumps({{"ok": True, "data": {{"deleted": "{runtime_name}"}}}}))
else:
    print(json.dumps({{"ok": False, "error": f"unexpected action {{action}}"}}))
"#,
                delete_log = delete_log.display(),
            );
            fs::write(&py_script, py_body).unwrap();
            let path = dir.path().join(script_name);
            let wrapper = format!(
                "#!/bin/sh\nexec \"{}\" -u \"{}\"\n",
                real_py.display(),
                py_script.display(),
            );
            fs::write(&path, wrapper).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            path
        };

        // Case 1: Malformed RuntimeInfo with `created: false` -> emits `colab_cleanup_skipped` +
        // manual instructions, and performs ZERO delete_runtime calls!
        let delete_log_1 = dir.path().join("deletes_unconfirmed.log");
        let mock_py_1 = make_mock_python(
            "mock_py_malformed_false",
            "runtimes/malformed-unconfirmed-9",
            false,
            &delete_log_1,
        );
        let (tx1, rx1) = mpsc::channel();
        let mut session1 = dummy_session_with(dir.path(), None, tx1);
        session1.config.python = mock_py_1;
        session1.python_verified = true;

        let (resp_tx1, resp_rx1) = mpsc::sync_channel(1);
        let req = Request::SwitchBackend {
            target: crate::colab::KernelTarget::ColabNew {
                variant: "VARIANT_GPU".into(),
                accelerator: "T4".into(),
                shape: "SHAPE_STANDARD".into(),
            },
        };
        assert!(
            session1
                .try_defer_async_request(
                    &req,
                    "cli",
                    resp_tx1,
                    Some(Instant::now() + Duration::from_secs(30)),
                )
                .is_none()
        );
        let Message::Async(res1) = rx1.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!("expected BackendSwitched");
        };
        session1.on_async(*res1);
        let Reply::Error { message: msg1, .. } = resp_rx1.recv().unwrap() else {
            panic!("expected error reply for malformed runtime");
        };
        assert!(
            !msg1.contains("cleanup pending")
                && msg1
                    .contains("automatic deletion was skipped because ownership was unconfirmed")
                && msg1.contains("turbobook colab runtimes")
                && msg1.contains("turbobook colab stop runtimes/malformed-unconfirmed-9"),
            "{msg1}"
        );
        assert!(
            session1
                .events
                .iter()
                .any(|e| e.event.kind == "colab_cleanup_skipped"),
            "malformed allocation with created:false must emit colab_cleanup_skipped"
        );
        assert!(
            !delete_log_1.exists(),
            "created:false must send ZERO delete_runtime requests"
        );
        session1.join_background_tasks();

        // Case 2: Malformed RuntimeInfo with `created: true` and < 50s remaining budget ->
        // routes through the 50s deferred-cleanup handler, replies immediately with cleanup
        // pending, deletes the runtime in background, and emits `colab_cleanup_completed`!
        let delete_log_2 = dir.path().join("deletes_created.log");
        let mock_py_2 = make_mock_python(
            "mock_py_malformed_true",
            "runtimes/malformed-created-9",
            true,
            &delete_log_2,
        );
        let (tx2, rx2) = mpsc::channel();
        let mut session2 = dummy_session_with(dir.path(), None, tx2);
        session2.config.python = mock_py_2;
        session2.python_verified = true;

        let (resp_tx2, resp_rx2) = mpsc::sync_channel(1);
        assert!(
            session2
                .try_defer_async_request(
                    &req,
                    "cli",
                    resp_tx2,
                    Some(Instant::now() + Duration::from_secs(30)),
                )
                .is_none()
        );
        let Message::Async(res2) = rx2.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!("expected BackendSwitched");
        };
        session2.on_async(*res2);
        let Reply::Error { message: msg2, .. } = resp_rx2.recv().unwrap() else {
            panic!("expected error reply for malformed created runtime");
        };
        assert!(
            msg2.contains("cleanup pending")
                && msg2.contains("runtimes/malformed-created-9")
                && msg2.contains("turbobook colab stop runtimes/malformed-created-9"),
            "{msg2}"
        );
        let Message::Async(rel2) = rx2.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!("expected ColabReleaseFinished");
        };
        session2.on_async(*rel2);
        assert!(
            session2
                .events
                .iter()
                .any(|e| e.event.kind == "colab_cleanup_completed"),
            "malformed allocation with created:true must complete deferred cleanup"
        );
        let deletes = fs::read_to_string(&delete_log_2).unwrap_or_default();
        assert!(
            deletes.contains("runtimes/malformed-created-9"),
            "expected delete_runtime for runtimes/malformed-created-9: {deletes}"
        );
        session2.join_background_tasks();
    }

    #[test]
    fn drive_pull_external_concurrent_write_bumps_revisions_marks_dirty_and_rejects_stale_edit_and_run_async_and_sync()
     {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();

        // === Part 1: Async `AsyncResult::DrivePull` path ===
        let async_nb_path = dir.path().join("ext_write_aba_async.ipynb");
        let cell_c = StoredCell::new("x = 'initial'".into());
        let cell_c_id = cell_c.id.clone();
        let cli_actor = Actor {
            id: "cli".into(),
            kind: ActorKind::Cli,
        };
        let mut cell_e = StoredCell::new("e = 'v2'".into());
        let cell_e_id = cell_e.id.clone();
        cell_e.set_source_revision(2);
        cell_e.record_result(1, &cli_actor); // genuinely stale result on E
        let mut initial_async = Notebook {
            cells: vec![cell_c, cell_e],
            ..Notebook::default()
        };
        storage::write_notebook(&async_nb_path, &mut initial_async).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(async_nb_path.clone()), tx);

        // Add & delete cell D at rev 2 so `highest_cell_revisions` remembers D -> 2 (ABA).
        let Reply::Cell(cell_d) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "d = 1".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        session
            .request(
                Request::Edit {
                    cell: cell_d.id.clone(),
                    revision: 1,
                    source: "d = 2".into(),
                    run: None,
                },
                "cli",
            )
            .unwrap();
        session
            .request(
                Request::Delete {
                    cell: cell_d.id.clone(),
                    revision: 2,
                },
                "cli",
            )
            .unwrap();
        session
            .save(session.revision, None, false, false, "cli")
            .unwrap();
        assert_eq!(session.revisions[&cell_c_id], 1);
        assert_eq!(
            session.highest_cell_revisions.get(&cell_d.id).copied(),
            Some(2)
        );

        // Drive pull has updated source for C, while external concurrent write overwrites disk
        // with DIFFERENT source for C at rev 1 (with fresh result_revision=1), restored D at
        // rev 1, and changed E at rev 2 (with stale result_revision=1)!
        let mut remote_c = StoredCell::new("x = 'drive_v2'".into());
        remote_c.id = cell_c_id.clone();
        let remote_nb = Notebook {
            cells: vec![remote_c],
            ..Notebook::default()
        };
        let staged =
            crate::drive::test_stage_drive_pull(&async_nb_path, &remote_nb, "rev-aba-async")
                .unwrap();

        let mut ext_c = StoredCell::new("x = 'external_concurrent_async'".into());
        ext_c.id = cell_c_id.clone();
        ext_c.set_source_revision(1);
        ext_c.record_result(1, &cli_actor); // fresh result matching incoming source_revision 1
        let mut ext_d = StoredCell::new("d = 'external_restored'".into());
        ext_d.id = cell_d.id.clone();
        ext_d.set_source_revision(1);
        let mut ext_e = StoredCell::new("e = 'external_changed'".into());
        ext_e.id = cell_e_id.clone();
        ext_e.set_source_revision(2);
        ext_e.record_result(1, &cli_actor); // stale result (1 < 2) must stay 1
        let mut external_nb = Notebook {
            cells: vec![ext_c, ext_d, ext_e],
            ..Notebook::default()
        };
        let abs_async = storage::absolute(&async_nb_path).unwrap();
        let ext_bytes = storage::notebook_bytes_for_path(&abs_async, &mut external_nb).unwrap();
        let ext_sha = storage::digest(&ext_bytes);

        storage::inject_post_persist_sync_fault(abs_async.clone());
        crate::drive::inject_post_replace_external_write(abs_async, ext_bytes);

        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        session.drive_sync_in_flight = true;
        session.on_async(AsyncResult::DrivePull {
            actor: "cli".into(),
            path: async_nb_path,
            discard_local: true,
            expected_revision: session.revision,
            expected_file_hash: session.file_hash.clone(),
            expected_draft_generation: session.draft_generation,
            result: Ok(staged),
            respond: resp_tx,
        });
        let Reply::DriveSyncCommittedWithError { outcome, .. } = resp_rx.recv().unwrap() else {
            panic!("expected DriveSyncCommittedWithError on external concurrent write");
        };
        assert!(outcome.conflict);
        assert_eq!(session.file_hash.as_deref(), Some(ext_sha.as_str()));
        assert_ne!(
            session.revision, session.saved,
            "adjusted in-memory revisions must mark session dirty to prevent silent overwrite"
        );
        // Revisions bumped monotonically and fresh vs stale result_revision translated accurately!
        assert_eq!(session.revisions[&cell_c_id], 2);
        assert_eq!(
            session.notebook.cells[0].source,
            "x = 'external_concurrent_async'"
        );
        assert_eq!(session.notebook.cells[0].source_revision(), 2);
        assert_eq!(session.notebook.cells[0].result_revision(), Some(2));
        assert_eq!(session.revisions[&cell_d.id], 3);
        assert_eq!(session.revisions[&cell_e_id], 3);
        assert_eq!(session.notebook.cells[2].result_revision(), Some(1));

        // Stale Edit AND stale Run at rev 1 MUST BOTH be rejected with CellChanged!
        let stale_edit = session
            .request(
                Request::Edit {
                    cell: cell_c_id.clone(),
                    revision: 1,
                    source: "x = 'stale_overwrite'".into(),
                    run: None,
                },
                "cli",
            )
            .unwrap_err();
        assert_eq!(stale_edit.cause, Some(ErrorCause::CellChanged));
        let stale_run = session
            .request(
                Request::Run {
                    cell: cell_c_id.clone(),
                    revision: 1,
                    request_id: "stale-async-run-1".into(),
                },
                "cli",
            )
            .unwrap_err();
        assert_eq!(stale_run.cause, Some(ErrorCause::CellChanged));
        let stale_d_edit = session
            .request(
                Request::Edit {
                    cell: cell_d.id.clone(),
                    revision: 1,
                    source: "d = 'stale'".into(),
                    run: None,
                },
                "cli",
            )
            .unwrap_err();
        assert_eq!(stale_d_edit.cause, Some(ErrorCause::CellChanged));
        assert_eq!(
            session.notebook.cells[0].source,
            "x = 'external_concurrent_async'"
        );
        // Editing at current rev 2 succeeds!
        session
            .request(
                Request::Edit {
                    cell: cell_c_id,
                    revision: 2,
                    source: "x = 'fresh_v3'".into(),
                    run: None,
                },
                "cli",
            )
            .unwrap();

        // === Part 2: Sync `drive_sync` path ===
        let sync_nb_path = dir.path().join("ext_write_aba_sync.ipynb");
        let sync_cell = StoredCell::new("y = 'sync_initial'".into());
        let sync_cell_id = sync_cell.id.clone();
        let mut initial_sync = Notebook {
            cells: vec![sync_cell],
            ..Notebook::default()
        };
        storage::write_notebook(&sync_nb_path, &mut initial_sync).unwrap();
        let abs_sync = storage::absolute(&sync_nb_path).unwrap();

        // Seed Drive sync manifest on disk and prepare remote staged `.ipynb`
        // that mock python's `drive_download` copies into `local_path`.
        let mut remote_sync_cell = StoredCell::new("y = 'drive_sync_remote'".into());
        remote_sync_cell.id = sync_cell_id.clone();
        let mut remote_sync_nb = Notebook {
            cells: vec![remote_sync_cell],
            ..Notebook::default()
        };
        crate::drive::save_manifest(
            &sync_nb_path,
            &crate::drive::DriveSyncManifest {
                file_id: "test-drive-file".into(),
                name: "ext_write_aba_sync.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-0".into()),
                remote_modified_time: Some("2026-01-01T00:00:00Z".into()),
                last_synced_at: Some("2026-01-01T00:00:00Z".into()),
                last_synced_sha256: None,
                conflict: false,
                conflict_message: None,
            },
        )
        .unwrap();
        let remote_fixture = dir.path().join("remote_fixture.ipynb");
        storage::write_notebook(&remote_fixture, &mut remote_sync_nb).unwrap();

        let mock_py_script = dir.path().join("mock_drive_sync.py");
        fs::write(
            &mock_py_script,
            format!(
                r#"import json, shutil, sys
req = json.loads(sys.stdin.read())
assert req.get("action") == "drive_download", req
shutil.copyfile(r"{fixture}", req.get("params", req)["local_path"])
print(json.dumps({{"ok": True, "data": {{"file": {{"id": "test-drive-file", "name": "ext_write_aba_sync.ipynb", "modified_time": "2026-01-01T00:00:00Z", "head_revision_id": "rev-aba-sync"}}}}}}))
"#,
                fixture = remote_fixture.display()
            ),
        )
        .unwrap();
        let mock_py = dir.path().join("mock_drive_sync");
        fs::write(
            &mock_py,
            format!(
                "#!/bin/sh\nexec \"{}\" -u \"{}\"\n",
                real_py.display(),
                mock_py_script.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&mock_py, fs::Permissions::from_mode(0o700)).unwrap();

        let (tx2, _rx2) = mpsc::channel();
        let mut sync_session = dummy_session_with(dir.path(), Some(sync_nb_path), tx2);
        sync_session.config.python = mock_py;
        sync_session.python_verified = true;
        assert_eq!(sync_session.revisions[&sync_cell_id], 1);

        let mut ext_sync_cell = StoredCell::new("y = 'external_concurrent_sync'".into());
        ext_sync_cell.id = sync_cell_id.clone();
        ext_sync_cell.set_source_revision(1);
        ext_sync_cell.record_result(1, &cli_actor);
        let mut ext_sync_nb = Notebook {
            cells: vec![ext_sync_cell],
            ..Notebook::default()
        };
        let ext_sync_bytes = storage::notebook_bytes_for_path(&abs_sync, &mut ext_sync_nb).unwrap();
        let ext_sync_sha = storage::digest(&ext_sync_bytes);

        storage::inject_post_persist_sync_fault(abs_sync.clone());
        crate::drive::inject_post_replace_external_write(abs_sync, ext_sync_bytes);

        let sync_reply = sync_session
            .drive_sync(false, true, true, None, None, None, None, "cli")
            .unwrap();
        let Reply::DriveSyncCommittedWithError {
            outcome: sync_outcome,
            ..
        } = sync_reply
        else {
            panic!("expected DriveSyncCommittedWithError from sync drive_sync: {sync_reply:?}");
        };
        assert!(sync_outcome.conflict);
        assert_eq!(
            sync_session.file_hash.as_deref(),
            Some(ext_sync_sha.as_str())
        );
        assert_ne!(
            sync_session.revision, sync_session.saved,
            "sync drive_sync must mark dirty when external notebook revisions are adjusted"
        );
        assert_eq!(sync_session.revisions[&sync_cell_id], 2);
        assert_eq!(
            sync_session.notebook.cells[0].source,
            "y = 'external_concurrent_sync'"
        );
        assert_eq!(sync_session.notebook.cells[0].result_revision(), Some(2));

        let stale_sync_edit = sync_session
            .request(
                Request::Edit {
                    cell: sync_cell_id.clone(),
                    revision: 1,
                    source: "y = 'stale_sync_overwrite'".into(),
                    run: None,
                },
                "cli",
            )
            .unwrap_err();
        assert_eq!(stale_sync_edit.cause, Some(ErrorCause::CellChanged));
        let stale_sync_run = sync_session
            .request(
                Request::Run {
                    cell: sync_cell_id,
                    revision: 1,
                    request_id: "stale-sync-run-1".into(),
                },
                "cli",
            )
            .unwrap_err();
        assert_eq!(stale_sync_run.cause, Some(ErrorCause::CellChanged));
    }

    #[test]
    fn confirmed_remote_delete_persists_unresolved_before_transmit_and_blocks_across_unreadable_shutdown_restart()
     {
        use crate::branches::BranchRequest;

        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let nb_path = dir.path().join("unreadable_shutdown_del.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut s1 = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);
        s1.init_family().unwrap();

        let cp_id = "81111111111111111111111111111111";
        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/unreadable-shutdown-rt".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: Some("k-unr".into()),
        };
        s1.backend = colab_backend.clone();
        let frozen_path = s1.branch.dir_for_test().join(format!("{cp_id}.tb"));
        let mut frozen = s1.notebook.clone();
        let ctx_hash = storage::write_notebook(&frozen_path, &mut frozen).unwrap();
        let family_path = s1.branch.dir_for_test().join("family.json");
        let mut raw_family: Value = storage::read_optional(&family_path).unwrap().unwrap();
        let branch_id = raw_family["nodes"][0]["info"]["id"].clone();
        raw_family["points"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "info": {
                    "id": cp_id,
                    "branch": branch_id,
                    "cell": s1.notebook.cells[0].id,
                    "run": "run-1",
                    "created_ms": 1,
                    "names": ["x"],
                    "size_bytes": 64,
                    "pinned": false,
                    "available": true,
                    "location": "Colab · T4",
                    "downloaded": false,
                    "colab": true
                },
                "manifest": "a".repeat(64),
                "context_hash": ctx_hash,
                "parent_hash": "b".repeat(64),
                "backend": colab_backend,
                "python": "/usr/bin/python3"
            }));
        storage::write_json(&family_path, &raw_family).unwrap();

        let silent_script = r#"
import json, os, socket, sys
with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}) + "\n").encode("utf-8"))
    with sock.makefile("rb") as ch:
        while ch.readline():
            pass
"#;
        let (wtx, _wrx) = mpsc::channel();
        let worker = Worker::start_with_script(&real_py, dir.path(), silent_script, wtx).unwrap();
        s1.worker_generation = 1;
        s1.install_worker(worker);

        // 1. Dispatch remote delete -> MUST persist `unresolved: true` BEFORE transmitting to worker!
        let op = s1
            .start_deferred_branch_op(
                &BranchRequest::DeleteCheckpoint {
                    checkpoint: cp_id.into(),
                },
                "cli",
                Instant::now() + Duration::from_secs(30),
            )
            .unwrap()
            .expect("expected WorkerRpc for remote delete");
        assert!(matches!(op, branches::DeferredBranchOp::WorkerRpc { .. }));
        let family_at_dispatch: Value = storage::read_optional(&family_path).unwrap().unwrap();
        assert_eq!(
            family_at_dispatch["points"][0]["pending_op"]["unresolved"],
            serde_json::json!(true),
            "unresolved: true MUST be persisted BEFORE remote delete is transmitted: {family_at_dispatch}"
        );
        let pre_corruption_bytes = fs::read(&family_path).unwrap();

        // 2. Catalog becomes unreadable BEFORE worker confirms remote deletion AND stays
        //    unreadable all the way through session shutdown!
        fs::write(&family_path, b"{unreadable-catalog").unwrap();
        let del_reply = s1.finish_async_delete(
            cp_id,
            serde_json::json!({"checkpoint_id": cp_id}),
            None,
            None,
        );
        assert!(matches!(del_reply, Reply::Error { .. }));
        s1.shutdown();
        drop(s1);

        // 3. Catalog storage later restores the last valid catalog written before corruption,
        //    and a brand-new session opens (old session socket is dead!).
        fs::write(&family_path, &pre_corruption_bytes).unwrap();
        let (tx2, _rx2) = mpsc::channel();
        let mut s2 = dummy_session_with(dir.path(), Some(nb_path), tx2);
        let state2 = s2.branch_state(false).unwrap();
        assert!(
            !state2.checkpoints[0].available,
            "reopened session must keep checkpoint unavailable"
        );
        let pin_err = s2
            .branch_action(
                BranchRequest::PinCheckpoint {
                    checkpoint: cp_id.into(),
                    pinned: true,
                },
                "cli",
            )
            .unwrap_err();
        assert!(
            pin_err.message.contains("being deleted"),
            "{}",
            pin_err.message
        );
        let branch_err = s2
            .branch_action(
                BranchRequest::CreateBranch {
                    checkpoint: cp_id.into(),
                    name: "must-block".into(),
                },
                "cli",
            )
            .unwrap_err();
        assert!(
            branch_err.message.contains("unavailable"),
            "{}",
            branch_err.message
        );
        // Explicit `--prune` cleanly resolves it.
        let Reply::Branch(pruned) = s2
            .branch_action(
                BranchRequest::PruneCheckpoint {
                    checkpoint: cp_id.into(),
                },
                "cli",
            )
            .unwrap()
        else {
            panic!();
        };
        assert!(pruned.checkpoints.is_empty());
    }

    #[test]
    fn shutdown_drains_queued_late_capture_receipt_and_persists_cleanup_for_next_session() {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let nb_path = dir.path().join("shutdown_drain_capture.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut s1 = dummy_session_with(dir.path(), Some(nb_path.clone()), tx.clone());
        s1.init_family().unwrap();

        let cp_id = "82222222222222222222222222222222";
        let manifest_sha = "7".repeat(64);
        let colab_a = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/shutdown-drain-a".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: Some("k-a".into()),
        };
        let colab_b = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/shutdown-drain-b".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "L4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · L4".into(),
            kernel_id: Some("k-b".into()),
        };

        // Colab capture timed out on worker gen 1 -> switched to Colab B (gen 2) while gen 1 is
        // still retiring with a queued capture receipt!
        s1.expired_checkpoints.insert(
            "req-late-shutdown-cap".into(),
            ExpiredCheckpointOp::Capture {
                checkpoint_id: cp_id.into(),
                backend: colab_a.clone(),
                runtime_name: Some("runtimes/shutdown-drain-a".into()),
                worker_generation: 1,
                late_manifest_sha256: None,
            },
        );
        s1.active_worker_forwarders.insert(1);
        s1.retiring_workers.insert(
            1,
            RetiringWorkerState {
                process_exited: false,
                forwarder_closed: false,
            },
        );
        s1.backend = colab_b;
        s1.worker_generation = 2;

        // Queue old worker's late capture receipt, exit, and forwarder close on `commands`!
        tx.send(Message::Worker(
            1,
            WorkerEvent::Checkpoint {
                request_id: "req-late-shutdown-cap".into(),
                result: serde_json::json!({
                    "checkpoint_id": cp_id,
                    "manifest_sha256": manifest_sha,
                    "size_bytes": 512,
                }),
                error: None,
            },
        ))
        .unwrap();
        tx.send(Message::Async(Box::new(AsyncResult::OldWorkerExited {
            generation: 1,
        })))
        .unwrap();
        tx.send(Message::Async(Box::new(
            AsyncResult::WorkerForwarderClosed { generation: 1 },
        )))
        .unwrap();

        // Shutdown drains queued receipts BEFORE reconciling & persists cleanup to disk!
        s1.finish_shutdown(rx, Duration::from_secs(2));
        let recorded = s1
            .unresolved_remote_capture_cleanups
            .get(cp_id)
            .expect("shutdown MUST process queued late capture receipt and record cleanup");
        assert_eq!(recorded.runtime_name, "runtimes/shutdown-drain-a");
        assert_eq!(recorded.manifest_sha256, manifest_sha);
        let sidecar = s1
            .branch
            .dir_for_test()
            .join("remote_capture_cleanups.json");
        assert!(
            sidecar.is_file(),
            "unresolved remote capture cleanup must be persisted to disk on shutdown"
        );
        drop(s1);

        // Next session on the same notebook loads persisted cleanup and dispatches delete when
        // attaching to `runtimes/shutdown-drain-a`!
        let (tx2, _rx2) = mpsc::channel();
        let mut s2 = dummy_session_with(dir.path(), Some(nb_path), tx2);
        let loaded = s2
            .unresolved_remote_capture_cleanups
            .get(cp_id)
            .expect("reopened session MUST load persisted remote capture cleanup");
        assert_eq!(loaded.runtime_name, "runtimes/shutdown-drain-a");
        assert_eq!(loaded.manifest_sha256, manifest_sha);

        let log_path = dir.path().join("reopened_cleanup.log");
        let script = format!(
            r#"
import json, os, socket, sys
def send(sock, obj):
    sock.sendall((json.dumps(obj) + "\n").encode("utf-8"))
with socket.socket(fileno=int(sys.argv[1])) as sock:
    send(sock, {{"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}})
    with sock.makefile("rb") as ch:
        while line := ch.readline():
            msg = json.loads(line)
            with open(r"{}", "a") as fh:
                fh.write(json.dumps(msg) + "\n")
            if msg.get("command") == "inspect_vars":
                send(sock, {{"event": "variables", "request_id": msg["request_id"], "variables": []}})
"#,
            log_path.display()
        );
        let (wtx, wrx) = mpsc::channel();
        let worker = Worker::start_with_script(&real_py, dir.path(), &script, wtx).unwrap();
        s2.backend = colab_a;
        s2.worker_generation = 1;
        s2.install_worker(worker);
        let req_id = s2
            .in_flight_remote_capture_cleanups
            .keys()
            .next()
            .cloned()
            .expect("reopened session must dispatch persisted remote cleanup");
        s2.worker.as_ref().unwrap().inspect_vars("flush").unwrap();
        assert!(matches!(
            wrx.recv_timeout(Duration::from_secs(5)).unwrap(),
            WorkerEvent::Variables { .. }
        ));
        let cmds = fs::read_to_string(&log_path).unwrap();
        assert!(cmds.contains("checkpoint_delete") && cmds.contains(cp_id));

        // Confirm deletion -> clears both memory AND persisted sidecar file!
        s2.on_worker(
            1,
            WorkerEvent::Checkpoint {
                request_id: req_id,
                result: serde_json::json!({"checkpoint_id": cp_id}),
                error: None,
            },
        );
        assert!(s2.unresolved_remote_capture_cleanups.is_empty());
        assert!(
            !sidecar.exists(),
            "persisted remote capture cleanup sidecar should clear once confirmed"
        );
    }

    #[test]
    fn incomplete_or_malformed_remote_capture_cleanup_receipt_retains_unresolved_record() {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);
        session.init_family().unwrap();

        let cp_id = "83333333333333333333333333333333";
        let manifest_sha = "8".repeat(64);
        let runtime_name = "runtimes/malformed-cleanup-rt";
        session.backend = crate::colab::KernelBackend::Colab {
            runtime_name: runtime_name.into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: Some("k-m".into()),
        };
        let silent_script = r#"
import json, os, socket, sys
with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}) + "\n").encode("utf-8"))
    with sock.makefile("rb") as ch:
        while ch.readline():
            pass
"#;
        let (wtx, _wrx) = mpsc::channel();
        let worker = Worker::start_with_script(&real_py, dir.path(), silent_script, wtx).unwrap();
        session.record_unresolved_remote_capture_cleanup(UnresolvedRemoteCaptureCleanup {
            checkpoint_id: cp_id.into(),
            runtime_name: runtime_name.into(),
            manifest_sha256: manifest_sha.clone(),
        });
        session.worker_generation = 1;
        session.install_worker(worker);

        for malformed in [
            serde_json::json!({}),
            serde_json::json!({"checkpoint_id": null}),
            serde_json::json!({"checkpoint_id": 12345}),
            serde_json::json!({"checkpoint_id": "wrong-checkpoint-id"}),
        ] {
            if session.in_flight_remote_capture_cleanups.is_empty() {
                assert!(session.dispatch_remote_capture_cleanup(
                    cp_id,
                    runtime_name,
                    &manifest_sha,
                ));
            }
            let req_id = session
                .in_flight_remote_capture_cleanups
                .keys()
                .next()
                .cloned()
                .unwrap();
            session.on_worker(
                1,
                WorkerEvent::Checkpoint {
                    request_id: req_id,
                    result: malformed.clone(),
                    error: None,
                },
            );
            assert!(
                session
                    .unresolved_remote_capture_cleanups
                    .contains_key(cp_id),
                "malformed delete receipt {malformed} MUST retain unresolved cleanup record"
            );
        }

        // Valid matching receipt clears the record!
        assert!(session.dispatch_remote_capture_cleanup(cp_id, runtime_name, &manifest_sha));
        let valid_req = session
            .in_flight_remote_capture_cleanups
            .keys()
            .next()
            .cloned()
            .unwrap();
        session.on_worker(
            1,
            WorkerEvent::Checkpoint {
                request_id: valid_req,
                result: serde_json::json!({"checkpoint_id": cp_id}),
                error: None,
            },
        );
        assert!(session.unresolved_remote_capture_cleanups.is_empty());
    }

    #[test]
    fn failed_checkpoint_publication_tracks_compensating_remote_delete_for_retry() {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);
        session.init_family().unwrap();

        let cp_id = "84444444444444444444444444444444";
        let manifest_sha = "9".repeat(64);
        let runtime_name = "runtimes/comp-delete-rt";
        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: runtime_name.into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: Some("k-comp".into()),
        };
        session.backend = colab_backend.clone();

        let silent_script = r#"
import json, os, socket, sys
with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}) + "\n").encode("utf-8"))
    with sock.makefile("rb") as ch:
        while ch.readline():
            pass
"#;
        let spawn_silent = || {
            let (wtx, _wrx) = mpsc::channel();
            Worker::start_with_script(&real_py, dir.path(), silent_script, wtx).unwrap()
        };
        session.worker_generation = 1;
        session.install_worker(spawn_silent());

        // Inject pre-persist write failure on `family.json` so checkpoint publication fails
        // cleanly without committing to the catalog!
        let family_path = session.branch.dir_for_test().join("family.json");
        storage::inject_pre_persist_write_fault(family_path);
        let pending = branches::PendingCapture {
            checkpoint_id: cp_id.into(),
            cell: "cell-1".into(),
            run: "run-1".into(),
            names: vec!["x".into()],
            frozen_cells: vec![StoredCell::new("x = 1".into())],
            parent_hash: "0".repeat(64),
            backend: colab_backend,
            review: None,
        };
        let reply = session.finish_async_capture(
            pending,
            serde_json::json!({
                "checkpoint_id": cp_id,
                "manifest_sha256": manifest_sha,
                "size_bytes": 128,
            }),
            None,
            None,
        );
        assert!(matches!(reply, Reply::Error { .. }));

        // Compensating remote delete MUST be tracked in BOTH unresolved AND in-flight maps!
        let unresolved = session
            .unresolved_remote_capture_cleanups
            .get(cp_id)
            .expect("failed publication must record unresolved remote cleanup");
        assert_eq!(unresolved.runtime_name, runtime_name);
        assert_eq!(unresolved.manifest_sha256, manifest_sha);
        assert_eq!(
            session.in_flight_remote_capture_cleanups.len(),
            1,
            "compensating delete must be tracked in in_flight_remote_capture_cleanups"
        );

        // Worker disconnects before confirming compensating delete -> MUST stay retained for retry!
        session.on_worker(1, WorkerEvent::Disconnected("worker died".into()));
        assert!(session.in_flight_remote_capture_cleanups.is_empty());
        assert!(
            session
                .unresolved_remote_capture_cleanups
                .contains_key(cp_id)
        );

        // Reattaching a new worker retries the compensating delete and clears once confirmed!
        session.worker_generation = 2;
        session.install_worker(spawn_silent());
        let retry_req = session
            .in_flight_remote_capture_cleanups
            .keys()
            .next()
            .cloned()
            .expect("reattached worker must retry failed compensating delete");
        session.on_worker(
            2,
            WorkerEvent::Checkpoint {
                request_id: retry_req,
                result: serde_json::json!({"checkpoint_id": cp_id}),
                error: None,
            },
        );
        assert!(session.unresolved_remote_capture_cleanups.is_empty());
    }

    #[test]
    fn held_catalog_lock_times_out_unresolved_reconcile_prune_and_runtime_absence_probe() {
        use crate::branches::BranchRequest;

        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("bounded_locks.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
        session.init_family().unwrap();

        let cp_id = "85555555555555555555555555555555";
        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/bounded-lock-rt".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: Some("k-bl".into()),
        };
        let frozen_path = session.branch.dir_for_test().join(format!("{cp_id}.tb"));
        let data_dir = session.branch.data().join(cp_id);
        fs::create_dir_all(&data_dir).unwrap();
        fs::write(data_dir.join("blob.bin"), b"keep").unwrap();
        let mut frozen = session.notebook.clone();
        let ctx_hash = storage::write_notebook(&frozen_path, &mut frozen).unwrap();
        let family_path = session.branch.dir_for_test().join("family.json");
        let mut raw_family: Value = storage::read_optional(&family_path).unwrap().unwrap();
        let branch_id = raw_family["nodes"][0]["info"]["id"].clone();
        raw_family["points"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "info": {
                    "id": cp_id,
                    "branch": branch_id,
                    "cell": session.notebook.cells[0].id,
                    "run": "run-1",
                    "created_ms": 1,
                    "names": ["x"],
                    "size_bytes": 64,
                    "pinned": false,
                    "available": true,
                    "location": "Colab · T4",
                    "downloaded": true,
                    "colab": true
                },
                "manifest": "b".repeat(64),
                "context_hash": ctx_hash,
                "parent_hash": "c".repeat(64),
                "backend": colab_backend,
                "python": "/usr/bin/python3"
            }));
        storage::write_json(&family_path, &raw_family).unwrap();

        let lock_path = session.branch.dir_for_test().join("family.lock");

        // 1. Held lock on `reconcile_unresolved_deletes` MUST time out against `op_deadline`!
        let cp_unres = "85555555555555555555555555555556";
        let _ = session.fail_async_delete_unresolved(cp_unres, "prior timeout".into(), None);
        {
            let _held = storage::lock(&lock_path).unwrap();
            let started = Instant::now();
            let err = session
                .start_deferred_branch_op(
                    &BranchRequest::DeleteCheckpoint {
                        checkpoint: cp_id.into(),
                    },
                    "cli",
                    Instant::now() + Duration::from_millis(60),
                )
                .err()
                .expect("held lock during unresolved reconcile must time out");
            assert_eq!(err.code, "unavailable");
            assert!(err.message.contains("timed out"), "{}", err.message);
            assert!(started.elapsed() < Duration::from_secs(2));
        }
        // Clear synthetic unresolved entry so prune/probe tests exercise their own locks cleanly.
        let _ = session.branch.reconcile_unresolved_deletes(
            &session.config.root,
            &session.config.id,
            None,
        );

        // 2. Held lock past deadline on `--prune` (`PruneCheckpoint`) MUST time out without deleting!
        {
            let _held = storage::lock(&lock_path).unwrap();
            let started = Instant::now();
            let err = session
                .start_deferred_branch_op(
                    &BranchRequest::PruneCheckpoint {
                        checkpoint: cp_id.into(),
                    },
                    "cli",
                    Instant::now() + Duration::from_millis(60),
                )
                .err()
                .expect("held lock past deadline on --prune must time out");
            assert_eq!(err.code, "unavailable");
            assert!(err.message.contains("timed out"), "{}", err.message);
            assert!(started.elapsed() < Duration::from_secs(2));
        }
        assert!(data_dir.exists() && frozen_path.is_file());

        // 3. Already-expired deadline on `--prune` (even when lock is free!) MUST NOT delete files!
        let past_deadline = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        let expired_prune = session
            .start_deferred_branch_op(
                &BranchRequest::PruneCheckpoint {
                    checkpoint: cp_id.into(),
                },
                "cli",
                past_deadline,
            )
            .err()
            .expect("already-expired --prune must time out before deleting");
        assert_eq!(expired_prune.code, "unavailable");
        assert!(data_dir.exists() && frozen_path.is_file());

        // 4. Runtime-absence probe completion (`AsyncResult::ColabCheckpointDeleteProbe`) with
        //    expired deadline or held lock past deadline MUST NOT delete local files!
        let (ptx1, prx1) = mpsc::sync_channel(1);
        session.checkpoint_probe_in_flight = true;
        session.on_async(AsyncResult::ColabCheckpointDeleteProbe {
            checkpoint_id: cp_id.into(),
            runtime_name: "runtimes/bounded-lock-rt".into(),
            deadline: past_deadline,
            result: crate::colab::RuntimeProbe::ConfirmedNotFound,
            respond: ptx1,
        });
        let Reply::Error { code, message, .. } = prx1.recv().unwrap() else {
            panic!("expired runtime-absence probe must return timeout error");
        };
        assert_eq!(code, "unavailable");
        assert!(message.contains("timed out"), "{message}");
        assert!(data_dir.exists() && frozen_path.is_file());

        {
            let _held = storage::lock(&lock_path).unwrap();
            let (ptx2, prx2) = mpsc::sync_channel(1);
            session.checkpoint_probe_in_flight = true;
            session.on_async(AsyncResult::ColabCheckpointDeleteProbe {
                checkpoint_id: cp_id.into(),
                runtime_name: "runtimes/bounded-lock-rt".into(),
                deadline: Instant::now() + Duration::from_millis(60),
                result: crate::colab::RuntimeProbe::ConfirmedNotFound,
                respond: ptx2,
            });
            let Reply::Error { code, message, .. } = prx2.recv().unwrap() else {
                panic!("held-lock runtime-absence probe must return timeout error");
            };
            assert_eq!(code, "unavailable");
            assert!(message.contains("timed out"), "{message}");
        }
        assert!(data_dir.exists() && frozen_path.is_file());

        // 5. Confirmed remote deletion (`finish_async_delete`) STILL reconciles locally!
        let Reply::Branch(after_confirmed) = session.finish_async_delete(
            cp_id,
            serde_json::json!({"checkpoint_id": cp_id}),
            None,
            None,
        ) else {
            panic!("confirmed remote delete must still reconcile locally");
        };
        assert!(after_confirmed.checkpoints.is_empty());
        assert!(!data_dir.exists() && !frozen_path.exists());
    }

    #[test]
    fn older_worker_generation_cannot_recreate_remote_capture_cleanup_completed_by_newer_generation()
     {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);
        session.init_family().unwrap();

        let cp_id = "86666666666666666666666666666666";
        let manifest_sha = "d".repeat(64);
        let runtime_name = "runtimes/gen-race-rt";
        session.backend = crate::colab::KernelBackend::Colab {
            runtime_name: runtime_name.into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: Some("k-gen".into()),
        };

        let silent_script = r#"
import json, os, socket, sys
with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}) + "\n").encode("utf-8"))
    with sock.makefile("rb") as ch:
        while ch.readline():
            pass
"#;
        let spawn_silent = || {
            let (wtx, _wrx) = mpsc::channel();
            Worker::start_with_script(&real_py, dir.path(), silent_script, wtx).unwrap()
        };

        session.record_unresolved_remote_capture_cleanup(UnresolvedRemoteCaptureCleanup {
            checkpoint_id: cp_id.into(),
            runtime_name: runtime_name.into(),
            manifest_sha256: manifest_sha.clone(),
        });

        // Worker gen 1 dispatches cleanup req_1, then starts retiring while gen 2 attaches!
        session.worker_generation = 1;
        session.install_worker(spawn_silent());
        let req_gen1 = session
            .in_flight_remote_capture_cleanups
            .keys()
            .next()
            .cloned()
            .expect("gen 1 cleanup in flight");
        let saved_gen1_cleanup = session.in_flight_remote_capture_cleanups[&req_gen1].clone();
        session.retiring_workers.insert(
            1,
            RetiringWorkerState {
                process_exited: false,
                forwarder_closed: false,
            },
        );

        // Worker gen 2 attaches and dispatches cleanup req_2 for the same tuple!
        session.worker_generation = 2;
        session.install_worker(spawn_silent());
        assert_eq!(session.in_flight_remote_capture_cleanups.len(), 2);
        let req_gen2 = session
            .in_flight_remote_capture_cleanups
            .iter()
            .find(|(_, c)| c.worker_generation == 2)
            .map(|(k, _)| k.clone())
            .expect("gen 2 cleanup in flight");

        // Gen 2 succeeds -> MUST retire gen 1's in-flight request AND record completed tuple!
        session.on_worker(
            2,
            WorkerEvent::Checkpoint {
                request_id: req_gen2,
                result: serde_json::json!({"checkpoint_id": cp_id}),
                error: None,
            },
        );
        assert!(session.unresolved_remote_capture_cleanups.is_empty());
        assert!(
            session.in_flight_remote_capture_cleanups.is_empty(),
            "gen 2 success must retire gen 1's duplicate in-flight cleanup"
        );

        // Delayed gen 1 failure, timeout, AND retirement MUST NEVER re-insert the completed tuple!
        session.finish_remote_capture_cleanup(
            saved_gen1_cleanup.clone(),
            1,
            serde_json::json!({}),
            Some("stale gen-1 error".into()),
        );
        assert!(session.unresolved_remote_capture_cleanups.is_empty());

        let mut expired_gen1 = saved_gen1_cleanup.clone();
        expired_gen1.deadline = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        session
            .in_flight_remote_capture_cleanups
            .insert("stale-gen1-timeout".into(), expired_gen1);
        let _ = session.expire_worker_rpcs();
        assert!(session.unresolved_remote_capture_cleanups.is_empty());

        session
            .in_flight_remote_capture_cleanups
            .insert("stale-gen1-retire".into(), saved_gen1_cleanup);
        session.retiring_workers.remove(&1);
        session.reconcile_expired_checkpoints(Some(1));
        assert!(
            session.unresolved_remote_capture_cleanups.is_empty(),
            "retiring older generation must NEVER recreate completed cleanup record"
        );
        let sidecar = session
            .branch
            .dir_for_test()
            .join("remote_capture_cleanups.json");
        assert!(!sidecar.exists());
    }

    #[test]
    fn widget_update_enforces_per_client_sequence_preserves_legacy_and_clears_on_restart() {
        // 1. Backwards-compatible serde: legacy JSON omits client_id/sequence and deserializes cleanly.
        let legacy_json = serde_json::json!({
            "command": "widget_update",
            "widget_id": "w_legacy",
            "value": 42
        });
        let decoded: Request = serde_json::from_value(legacy_json).unwrap();
        assert_eq!(
            decoded,
            Request::WidgetUpdate {
                widget_id: "w_legacy".into(),
                value: serde_json::json!(42),
                client_id: None,
                sequence: None,
                kernel_generation: None,
            }
        );
        let reencoded = serde_json::to_value(&decoded).unwrap();
        assert!(reencoded.get("client_id").is_none());
        assert!(reencoded.get("sequence").is_none());
        assert!(reencoded.get("kernel_generation").is_none());

        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let log_path = dir.path().join("widget_updates.log");
        let make_worker = |log: &Path| {
            let script = format!(
                r#"
import json, os, socket, sys
def send(sock, obj):
    sock.sendall((json.dumps(obj) + "\n").encode("utf-8"))
with socket.socket(fileno=int(sys.argv[1])) as sock:
    send(sock, {{"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}})
    with sock.makefile("rb") as ch:
        while line := ch.readline():
            msg = json.loads(line)
            if msg.get("command") == "widget_update":
                with open(r"{}", "a") as fh:
                    fh.write(json.dumps({{"widget_id": msg["widget_id"], "value": msg["value"]}}) + "\n")
            elif msg.get("command") == "inspect_vars":
                send(sock, {{"event": "variables", "request_id": msg["request_id"], "variables": []}})
"#,
                log.display()
            );
            let (wtx, wrx) = mpsc::channel();
            let worker = Worker::start_with_script(&real_py, dir.path(), &script, wtx).unwrap();
            (worker, wrx)
        };

        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);
        let (worker1, wrx1) = make_worker(&log_path);
        session.worker_generation = 1;
        session.install_worker(worker1);

        // Send (c1, w1, seq=2, value=20) -> forwarded!
        assert_eq!(
            session
                .request(
                    Request::WidgetUpdate {
                        widget_id: "w1".into(),
                        value: serde_json::json!(20),
                        client_id: Some("c1".into()),
                        sequence: Some(2),
                        kernel_generation: None,
                    },
                    "desktop",
                )
                .unwrap(),
            Reply::Ok
        );
        let gen_after_seq2 = session.vars_generation;

        // Out-of-order (c1, w1, seq=1, value=10) arriving AFTER seq=2 -> Reply::Ok, NOT forwarded!
        assert_eq!(
            session
                .request(
                    Request::WidgetUpdate {
                        widget_id: "w1".into(),
                        value: serde_json::json!(10),
                        client_id: Some("c1".into()),
                        sequence: Some(1),
                        kernel_generation: None,
                    },
                    "desktop",
                )
                .unwrap(),
            Reply::Ok
        );
        assert_eq!(
            session.vars_generation, gen_after_seq2,
            "stale sequence must not bump vars_generation"
        );

        // Duplicate (c1, w1, seq=2, value=20) -> Reply::Ok, NOT forwarded!
        assert_eq!(
            session
                .request(
                    Request::WidgetUpdate {
                        widget_id: "w1".into(),
                        value: serde_json::json!(20),
                        client_id: Some("c1".into()),
                        sequence: Some(2),
                        kernel_generation: None,
                    },
                    "desktop",
                )
                .unwrap(),
            Reply::Ok
        );
        assert_eq!(session.vars_generation, gen_after_seq2);

        // Newer (c1, w1, seq=3, value=30), different client (c2, w1, seq=1, value=99), and legacy
        // (None, None, value=100) -> ALL forwarded!
        for req in [
            Request::WidgetUpdate {
                widget_id: "w1".into(),
                value: serde_json::json!(30),
                client_id: Some("c1".into()),
                sequence: Some(3),
                kernel_generation: None,
            },
            Request::WidgetUpdate {
                widget_id: "w1".into(),
                value: serde_json::json!(99),
                client_id: Some("c2".into()),
                sequence: Some(1),
                kernel_generation: None,
            },
            Request::WidgetUpdate {
                widget_id: "w1".into(),
                value: serde_json::json!(100),
                client_id: None,
                sequence: None,
                kernel_generation: None,
            },
        ] {
            assert_eq!(session.request(req, "desktop").unwrap(), Reply::Ok);
        }

        // Flush worker1 and check exact forwarded values!
        session
            .worker
            .as_ref()
            .unwrap()
            .inspect_vars("flush-1")
            .unwrap();
        assert!(matches!(
            wrx1.recv_timeout(Duration::from_secs(5)).unwrap(),
            WorkerEvent::Variables { .. }
        ));
        let forwarded_1: Vec<Value> = fs::read_to_string(&log_path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            forwarded_1,
            vec![
                serde_json::json!({"widget_id": "w1", "value": 20}),
                serde_json::json!({"widget_id": "w1", "value": 30}),
                serde_json::json!({"widget_id": "w1", "value": 99}),
                serde_json::json!({"widget_id": "w1", "value": 100}),
            ],
            "out-of-order seq=1 and duplicate seq=2 MUST NOT be forwarded to Python"
        );

        // Restart kernel -> clears widget_update_sequences so (c1, w1, seq=1) is accepted again!
        session
            .request(Request::RestartKernel { python: None }, "desktop")
            .unwrap();
        assert!(session.widget_update_sequences.is_empty());
        let log_path_2 = dir.path().join("widget_updates_after_restart.log");
        let (worker2, wrx2) = make_worker(&log_path_2);
        session.install_worker(worker2);
        assert_eq!(
            session
                .request(
                    Request::WidgetUpdate {
                        widget_id: "w1".into(),
                        value: serde_json::json!(1),
                        client_id: Some("c1".into()),
                        sequence: Some(1),
                        kernel_generation: None,
                    },
                    "desktop",
                )
                .unwrap(),
            Reply::Ok
        );
        session
            .worker
            .as_ref()
            .unwrap()
            .inspect_vars("flush-2")
            .unwrap();
        assert!(matches!(
            wrx2.recv_timeout(Duration::from_secs(5)).unwrap(),
            WorkerEvent::Variables { .. }
        ));
        let forwarded_2: Vec<Value> = fs::read_to_string(&log_path_2)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            forwarded_2,
            vec![serde_json::json!({"widget_id": "w1", "value": 1})]
        );
    }

    #[test]
    fn checkpoint_timeout_and_reconnect_failure_respect_deadline_under_held_catalog_lock() {
        use crate::branches::BranchRequest;

        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let nb_path = dir.path().join("cp_timeout_lock.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);
        session.init_family().unwrap();

        let cp_dl = "91111111111111111111111111111111";
        let cp_del = "92222222222222222222222222222222";
        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/cp-timeout-rt".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: Some("k-tmo".into()),
        };
        session.backend = colab_backend.clone();
        let family_path = session.branch.dir_for_test().join("family.json");
        let lock_path = session.branch.dir_for_test().join("family.lock");

        let add_point = |cp_id: &str| {
            let frozen_path = session.branch.dir_for_test().join(format!("{cp_id}.tb"));
            let mut frozen = session.notebook.clone();
            let ctx_hash = storage::write_notebook(&frozen_path, &mut frozen).unwrap();
            let mut raw_family: Value = storage::read_optional(&family_path).unwrap().unwrap();
            let branch_id = raw_family["nodes"][0]["info"]["id"].clone();
            raw_family["points"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "info": {
                        "id": cp_id,
                        "branch": branch_id,
                        "cell": session.notebook.cells[0].id,
                        "run": "run-1",
                        "created_ms": 1,
                        "names": ["x"],
                        "size_bytes": 64,
                        "pinned": false,
                        "available": true,
                        "location": "Colab · T4",
                        "downloaded": false,
                        "colab": true
                    },
                    "manifest": "a".repeat(64),
                    "context_hash": ctx_hash,
                    "parent_hash": "b".repeat(64),
                    "backend": colab_backend,
                    "python": "/usr/bin/python3",
                    "pending_op": null
                }));
            storage::write_json(&family_path, &raw_family).unwrap();
        };
        add_point(cp_dl);
        add_point(cp_del);

        // Silent worker that never replies to checkpoint commands.
        let silent_script = r#"
import json, os, socket, sys
with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}) + "\n").encode("utf-8"))
    with sock.makefile("rb") as ch:
        while ch.readline():
            pass
"#;
        let (wtx, _wrx) = mpsc::channel();
        let worker = Worker::start_with_script(&real_py, dir.path(), silent_script, wtx).unwrap();
        session.worker_generation = 1;
        session.install_worker(worker);

        // (A) Download timeout under held catalog lock -> replies immediately WITHOUT blocking!
        let (dl_tx, dl_rx) = mpsc::sync_channel(1);
        assert!(
            session
                .try_defer_async_request(
                    &Request::Branch {
                        action: BranchRequest::DownloadCheckpoint {
                            checkpoint: cp_dl.into(),
                        },
                    },
                    "cli",
                    dl_tx,
                    Some(Instant::now() + Duration::from_secs(5)),
                )
                .is_none()
        );
        let dl_req_id = session.pending_worker_rpcs.keys().next().cloned().unwrap();
        session
            .pending_worker_rpcs
            .get_mut(&dl_req_id)
            .unwrap()
            .deadline = Instant::now() + Duration::from_millis(60);
        {
            let _held_lock = storage::lock(&lock_path).unwrap();
            thread::sleep(Duration::from_millis(75));
            let t0 = Instant::now();
            assert!(session.expire_worker_rpcs());
            assert!(
                t0.elapsed() < Duration::from_millis(500),
                "download timeout cleanup MUST NOT block on held catalog lock: {:?}",
                t0.elapsed()
            );
            let reply = dl_rx.recv_timeout(Duration::from_secs(1)).unwrap();
            assert!(
                matches!(
                    reply,
                    Reply::Error {
                        cause: Some(ErrorCause::Disconnected),
                        ..
                    }
                ),
                "expected timeout error reply: {reply:?}"
            );
        }
        // Once lock is released, deferred download pending_op clear reconciles cleanly!
        session
            .branch
            .reconcile_unresolved_deletes(&session.config.root, &session.config.id, None)
            .unwrap();
        let fam_after_dl: Value = storage::read_optional(&family_path).unwrap().unwrap();
        let dl_pt = fam_after_dl["points"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["info"]["id"] == cp_dl)
            .unwrap();
        assert!(
            dl_pt["pending_op"].is_null(),
            "deferred download pending_op must clear once lock releases: {dl_pt}"
        );

        // (B) Remote deletion timeout under held catalog lock -> replies immediately while
        //     retaining persistent unresolved deletion marker, and confirmed late delete still
        //     reconciles cleanly!
        let (del_tx, del_rx) = mpsc::sync_channel(1);
        assert!(
            session
                .try_defer_async_request(
                    &Request::Branch {
                        action: BranchRequest::DeleteCheckpoint {
                            checkpoint: cp_del.into(),
                        },
                    },
                    "cli",
                    del_tx,
                    Some(Instant::now() + Duration::from_secs(5)),
                )
                .is_none()
        );
        let del_req_id = session.pending_worker_rpcs.keys().next().cloned().unwrap();
        session
            .pending_worker_rpcs
            .get_mut(&del_req_id)
            .unwrap()
            .deadline = Instant::now() + Duration::from_millis(60);
        {
            let _held_lock = storage::lock(&lock_path).unwrap();
            thread::sleep(Duration::from_millis(75));
            let t0 = Instant::now();
            assert!(session.expire_worker_rpcs());
            assert!(
                t0.elapsed() < Duration::from_millis(500),
                "remote delete timeout MUST NOT block on held catalog lock: {:?}",
                t0.elapsed()
            );
            let reply = del_rx.recv_timeout(Duration::from_secs(1)).unwrap();
            assert!(
                matches!(
                    reply,
                    Reply::Error {
                        cause: Some(ErrorCause::Disconnected),
                        ..
                    }
                ),
                "expected timeout error reply: {reply:?}"
            );
        }
        // Persistent unresolved marker MUST still be on disk!
        let fam_after_del_tmo: Value = storage::read_optional(&family_path).unwrap().unwrap();
        let del_pt = fam_after_del_tmo["points"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["info"]["id"] == cp_del)
            .unwrap();
        assert_eq!(del_pt["pending_op"]["kind"], "deleting");
        assert_eq!(del_pt["pending_op"]["unresolved"], true);
        // Confirmed late remote delete STILL completes reconciliation!
        session.on_worker(
            1,
            WorkerEvent::Checkpoint {
                request_id: del_req_id,
                result: serde_json::json!({"checkpoint_id": cp_del}),
                error: None,
            },
        );
        let fam_after_confirm: Value = storage::read_optional(&family_path).unwrap().unwrap();
        assert!(
            fam_after_confirm["points"]
                .as_array()
                .unwrap()
                .iter()
                .all(|p| p["info"]["id"] != cp_del),
            "confirmed late remote deletion must still reconcile and remove checkpoint"
        );

        // (C) Child branch reconnect failure under held catalog lock -> returns error immediately
        //     without blocking on `restore_status`, and reconciles `available = false` once unlocked!
        let cp_origin = cp_dl;
        let child_id = "93333333333333333333333333333333";
        let child_dir = session.branch.dir_for_test().join(child_id);
        fs::create_dir_all(&child_dir).unwrap();
        let child_nb_path = child_dir.join("notebook.tb");
        let mut child_nb = session.notebook.clone();
        storage::write_notebook(&child_nb_path, &mut child_nb).unwrap();
        {
            let mut raw_family: Value = storage::read_optional(&family_path).unwrap().unwrap();
            let parent_id = raw_family["nodes"][0]["info"]["id"].clone();
            raw_family["nodes"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "info": {
                        "id": child_id,
                        "name": "child",
                        "path": child_nb_path,
                        "parent": parent_id,
                        "checkpoint": cp_origin,
                        "inherited": 1,
                        "session": null,
                        "available": true,
                        "last_run": null,
                        "compute": "Colab · T4"
                    },
                    "marks": {},
                    "local_copy": null
                }));
            storage::write_json(&family_path, &raw_family).unwrap();
        }
        let (ctx, _crx) = mpsc::channel();
        let mut child_session = dummy_session_with(dir.path(), Some(child_nb_path), ctx);
        assert!(child_session.branch.child());
        child_session.backend = colab_backend.clone();
        child_session.worker_generation = 0;

        {
            let _held_lock = storage::lock(&lock_path).unwrap();
            let (rec_tx, rec_rx) = mpsc::sync_channel(1);
            let expired = Instant::now() - Duration::from_millis(10);
            let t0 = Instant::now();
            child_session.finish_checkpoint_worker_reconnect(
                branches::PendingReconnectCheckpoint::Download {
                    checkpoint_id: cp_origin.into(),
                    manifest: "a".repeat(64),
                },
                0,
                colab_backend.clone(),
                expired,
                branches::ReconnectWorkerOutcome::LaunchFailed(anyhow::anyhow!(
                    "simulated reconnect failure"
                )),
                None,
                rec_tx,
            );
            assert!(
                t0.elapsed() < Duration::from_millis(400),
                "child reconnect failure MUST NOT block on held catalog lock: {:?}",
                t0.elapsed()
            );
            let reply = rec_rx.recv_timeout(Duration::from_millis(200)).unwrap();
            assert!(matches!(reply, Reply::Error { .. }), "{reply:?}");
        }
        child_session
            .branch
            .reconcile_unresolved_deletes(
                &child_session.config.root,
                &child_session.config.id,
                None,
            )
            .unwrap();
        let fam_child: Value = storage::read_optional(&family_path).unwrap().unwrap();
        let child_node = fam_child["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["info"]["id"] == child_id)
            .unwrap();
        assert_eq!(
            child_node["info"]["available"], false,
            "deferred child restore_status(false) must reconcile once catalog lock is released"
        );
    }

    #[test]
    fn stop_replies_immediately_during_long_background_job_and_still_drains_and_persists_cleanups()
    {
        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("stop_fast.tb");
        let mut nb = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut nb).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx.clone());
        session.init_family().unwrap();

        let branch_dir = session.branch.dir_for_test().to_path_buf();
        let sock_path = client::session_socket(&session.config.root, &session.config.id);
        fs::write(&sock_path, b"placeholder").unwrap();

        let cp_id = "94444444444444444444444444444444";
        let manifest_sha = "c".repeat(64);
        let colab_a = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/stop-drain-a".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: Some("k-a".into()),
        };
        session.expired_checkpoints.insert(
            "req-stop-late-cap".into(),
            ExpiredCheckpointOp::Capture {
                checkpoint_id: cp_id.into(),
                backend: colab_a,
                runtime_name: Some("runtimes/stop-drain-a".into()),
                worker_generation: 1,
                late_manifest_sha256: None,
            },
        );
        session.retiring_workers.insert(
            1,
            RetiringWorkerState {
                process_exited: false,
                forwarder_closed: false,
            },
        );
        session.worker_generation = 2;

        // Simulate a long-running background Colab allocation (waits for cancellation, then takes
        // 300ms to release resources — far longer than `Request::Stop`'s immediate reply!).
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_bg = cancel_flag.clone();
        let bg_finished = Arc::new(AtomicBool::new(false));
        let bg_done = bg_finished.clone();
        session.switch_backend_in_flight = true;
        session.switch_backend_cancel = Some(cancel_flag.clone());
        session.switch_backend_task = Some(thread::spawn(move || {
            let start = Instant::now();
            while !cancel_bg.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(5) {
                thread::sleep(Duration::from_millis(10));
            }
            // Simulate allocation release taking 600ms AFTER cancel was requested.
            thread::sleep(Duration::from_millis(600));
            bg_done.store(true, Ordering::SeqCst);
        }));

        let run_thread = thread::spawn(move || {
            session.run(rx);
        });

        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        let (sent_tx, sent_rx) = mpsc::channel();
        let t0 = Instant::now();
        tx.send(Message::Request(
            Envelope {
                version: 1,
                actor: "cli".into(),
                request: Request::Stop { force: true },
            },
            resp_tx,
            sent_rx,
            None,
        ))
        .unwrap();

        let reply = resp_rx.recv_timeout(Duration::from_millis(400)).unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(reply, Reply::Ok);
        assert!(
            elapsed < Duration::from_millis(400),
            "Request::Stop MUST reply immediately before 600ms background job completes, took {elapsed:?}"
        );
        assert!(
            cancel_flag.load(Ordering::SeqCst),
            "Stop must request cancellation of active background job before replying"
        );
        assert!(
            !sock_path.exists(),
            "Stop must close session socket admission before replying"
        );
        assert!(
            !bg_finished.load(Ordering::SeqCst),
            "background allocation release should still be running after immediate Reply::Ok"
        );
        let _ = sent_tx.send(());

        // Deliver late capture receipt + retiring worker exit while final shutdown drains!
        thread::sleep(Duration::from_millis(50));
        tx.send(Message::Worker(
            1,
            WorkerEvent::Checkpoint {
                request_id: "req-stop-late-cap".into(),
                result: serde_json::json!({
                    "checkpoint_id": cp_id,
                    "manifest_sha256": manifest_sha,
                    "size_bytes": 256,
                }),
                error: None,
            },
        ))
        .unwrap();
        tx.send(Message::Async(Box::new(AsyncResult::OldWorkerExited {
            generation: 1,
        })))
        .unwrap();
        tx.send(Message::Async(Box::new(
            AsyncResult::WorkerForwarderClosed { generation: 1 },
        )))
        .unwrap();

        run_thread.join().unwrap();
        assert!(
            bg_finished.load(Ordering::SeqCst),
            "final shutdown MUST join background allocation job before process exit"
        );
        let sidecar = branch_dir.join("remote_capture_cleanups.json");
        let persisted: Vec<UnresolvedRemoteCaptureCleanup> = storage::read_optional(&sidecar)
            .unwrap()
            .unwrap_or_default();
        assert!(
            persisted.iter().any(|e| {
                e.checkpoint_id == cp_id
                    && e.runtime_name == "runtimes/stop-drain-a"
                    && e.manifest_sha256 == manifest_sha
            }),
            "final shutdown MUST drain late capture receipts and persist unresolved cleanups: {persisted:?}"
        );
    }

    #[test]
    fn capture_preparation_and_review_approval_respect_budget_lock_deadline_and_dispatch_zero_commands()
     {
        use crate::branches::BranchRequest;
        use crate::guided::{Action, BranchProposal, Decision, Mode, Policy, Submission};

        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let log_path = dir.path().join("capture_commands.log");
        let nb_path = dir.path().join("budget_deadline.tb");
        let mut nb = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut nb).unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
        session.init_family().unwrap();

        let script = format!(
            r#"
import json, os, socket, sys
def send(sock, obj):
    sock.sendall((json.dumps(obj) + "\n").encode("utf-8"))
with socket.socket(fileno=int(sys.argv[1])) as sock:
    send(sock, {{"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}})
    with sock.makefile("rb") as ch:
        while line := ch.readline():
            msg = json.loads(line)
            if str(msg.get("command", "")).startswith("checkpoint_"):
                with open(r"{}", "a") as fh:
                    fh.write(json.dumps(msg) + "\n")
            elif msg.get("command") == "inspect_vars":
                send(sock, {{"event": "variables", "request_id": msg["request_id"], "variables": []}})
"#,
            log_path.display()
        );
        let (wtx, wrx) = mpsc::channel();
        let worker = Worker::start_with_script(&real_py, dir.path(), &script, wtx).unwrap();
        session.worker_generation = 1;
        session.install_worker(worker);

        // Seed a succeeded cell run so capture preparation passes cell validation.
        let cell_id = session.notebook.cells[0].id.clone();
        let cell_rev = session.revisions[&cell_id];
        let run_id = "run-succeeded-budget".to_owned();
        session.runs.insert(
            run_id.clone(),
            Run {
                id: run_id.clone(),
                cell: Some(cell_id),
                revision: Some(cell_rev),
                source: "x = 1".into(),
                actor: "cli".into(),
                started: true,
                outcome: Some(Outcome::Succeeded),
                outputs: Vec::new(),
                duration_ms: Some(1),
            },
        );
        session.branch.last = Some(run_id);

        let budget_lock_path = session
            .branch
            .dir_for_test()
            .parent()
            .unwrap()
            .join("budget.lock");

        // (A) Direct checkpoint request with 60ms deadline while budget.lock is held for 250ms:
        {
            let lock_file = storage::lock(&budget_lock_path).unwrap();
            let releaser = thread::spawn(move || {
                thread::sleep(Duration::from_millis(250));
                drop(lock_file);
            });
            let deadline = Instant::now() + Duration::from_millis(60);
            let err = session
                .start_deferred_branch_op(
                    &BranchRequest::CreateCheckpoint {
                        names: vec!["x".into()],
                    },
                    "cli",
                    deadline,
                )
                .err()
                .expect("must time out waiting for budget lock");
            assert_eq!(err.code, "unavailable");
            assert_eq!(err.cause, Some(ErrorCause::Disconnected));
            releaser.join().unwrap();
        }

        // (B) Review approval path with 60ms deadline while budget.lock is held for 250ms:
        let submission = Submission {
            request_id: "rev-budget-timeout".into(),
            turn: "turn-1".into(),
            policy: Policy {
                mode: Mode::Explore,
                explore_turbo: false,
                live_turbo: false,
            },
            anchor: None,
            action: Action::Branch {
                proposal: BranchProposal::CreateCheckpoint {
                    names: vec!["x".into()],
                },
            },
        };
        let Reply::Review(review) = session
            .request(Request::SubmitReview { item: submission }, "agent:codex")
            .unwrap()
        else {
            panic!("expected Review");
        };
        {
            let lock_file = storage::lock(&budget_lock_path).unwrap();
            let releaser = thread::spawn(move || {
                thread::sleep(Duration::from_millis(250));
                drop(lock_file);
            });
            let (resp_tx, resp_rx) = mpsc::sync_channel(1);
            let deadline = Instant::now() + Duration::from_millis(60);
            assert!(
                session
                    .try_defer_async_request(
                        &Request::ResolveReview {
                            id: review.id.clone(),
                            decision: Decision::Allow,
                        },
                        "user",
                        resp_tx,
                        Some(deadline),
                    )
                    .is_none()
            );
            let reply = resp_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(
                matches!(
                    reply,
                    Reply::Error {
                        cause: Some(ErrorCause::Disconnected),
                        ..
                    }
                ),
                "expected timeout error for review approval: {reply:?}"
            );
            // Review must be settled cleanly (NOT stuck resolving/pending for 30m)!
            let Reply::Review(settled) = session
                .request(Request::GetReview { id: review.id }, "agent:codex")
                .unwrap()
            else {
                panic!("expected Review");
            };
            assert_eq!(settled.decision, Some(Decision::Reject));
            releaser.join().unwrap();
        }

        // Flush worker and verify ZERO capture commands EVER reached Python!
        session
            .worker
            .as_ref()
            .unwrap()
            .inspect_vars("flush-budget-check")
            .unwrap();
        assert!(matches!(
            wrx.recv_timeout(Duration::from_secs(5)).unwrap(),
            WorkerEvent::Variables { .. }
        ));
        let logged = fs::read_to_string(&log_path).unwrap_or_default();
        assert!(
            logged.trim().is_empty(),
            "ZERO checkpoint capture commands may reach Python after deadline: {logged}"
        );
    }

    #[test]
    fn widget_update_enforces_kernel_generation_and_retries_cleanly_after_worker_disconnect() {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let make_worker = |log: &Path| {
            let script = format!(
                r#"
import json, os, socket, sys
def send(sock, obj):
    sock.sendall((json.dumps(obj) + "\n").encode("utf-8"))
with socket.socket(fileno=int(sys.argv[1])) as sock:
    send(sock, {{"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}})
    with sock.makefile("rb") as ch:
        while line := ch.readline():
            msg = json.loads(line)
            if msg.get("command") == "widget_update":
                with open(r"{}", "a") as fh:
                    fh.write(json.dumps({{"widget_id": msg["widget_id"], "value": msg["value"]}}) + "\n")
            elif msg.get("command") == "inspect_vars":
                send(sock, {{"event": "variables", "request_id": msg["request_id"], "variables": []}})
"#,
                log.display()
            );
            let (wtx, wrx) = mpsc::channel();
            let worker = Worker::start_with_script(&real_py, dir.path(), &script, wtx).unwrap();
            (worker, wrx)
        };

        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);
        // Fresh session starts at kernel_generation 0.
        assert_eq!(session.snapshot().kernel_generation, 0);
        assert_eq!(session.state().kernel_generation, 0);

        // Lazy `ensure_worker` MUST NOT bump `kernel_generation` (stays 0)!
        session.ensure_worker().unwrap();
        assert_eq!(session.snapshot().kernel_generation, 0);
        drop(session.worker.take());

        // Sequenced update while worker is disconnected -> retryable Disconnected error WITHOUT
        // advancing `widget_update_sequences` or bumping `vars_generation`!
        let vars_before = session.vars_generation;
        let err = session
            .request(
                Request::WidgetUpdate {
                    widget_id: "w1".into(),
                    value: serde_json::json!(42),
                    client_id: Some("c1".into()),
                    sequence: Some(1),
                    kernel_generation: Some(0),
                },
                "desktop",
            )
            .unwrap_err();
        assert_eq!(err.code, "unavailable");
        assert_eq!(err.cause, Some(ErrorCause::Disconnected));
        assert!(
            session.widget_update_sequences.is_empty(),
            "failed sequenced update must NOT advance widget_update_sequences"
        );
        assert_eq!(
            session.vars_generation, vars_before,
            "failed sequenced update must NOT bump vars_generation"
        );

        // Reconnect worker in SAME generation (0) -> retry of (c1, w1, seq=1) delivers cleanly!
        let log0 = dir.path().join("gen0.log");
        let (w0, rx0) = make_worker(&log0);
        session.install_worker(w0);
        assert_eq!(
            session
                .request(
                    Request::WidgetUpdate {
                        widget_id: "w1".into(),
                        value: serde_json::json!(42),
                        client_id: Some("c1".into()),
                        sequence: Some(1),
                        kernel_generation: Some(0),
                    },
                    "desktop",
                )
                .unwrap(),
            Reply::Ok
        );
        assert_eq!(
            session
                .widget_update_sequences
                .get(&("c1".into(), "w1".into())),
            Some(&1)
        );
        session.worker.as_ref().unwrap().inspect_vars("f0").unwrap();
        assert!(matches!(
            rx0.recv_timeout(Duration::from_secs(5)).unwrap(),
            WorkerEvent::Variables { .. }
        ));
        assert_eq!(
            fs::read_to_string(&log0).unwrap().lines().count(),
            1,
            "retried sequenced update must deliver once after reconnect"
        );

        // 1. RestartKernel increments kernel_generation 0 -> 1 & rejects old gen=0!
        session
            .request(Request::RestartKernel { python: None }, "desktop")
            .unwrap();
        assert_eq!(session.snapshot().kernel_generation, 1);
        let log1 = dir.path().join("gen1.log");
        let (w1, rx1) = make_worker(&log1);
        session.install_worker(w1);
        let vars_g1 = session.vars_generation;
        assert_eq!(
            session
                .request(
                    Request::WidgetUpdate {
                        widget_id: "w1".into(),
                        value: serde_json::json!(999),
                        client_id: Some("c1".into()),
                        sequence: Some(2),
                        kernel_generation: Some(0),
                    },
                    "desktop",
                )
                .unwrap(),
            Reply::Ok
        );
        assert_eq!(session.vars_generation, vars_g1);
        assert!(session.widget_update_sequences.is_empty());

        // 2. Backend switch increments kernel_generation 1 -> 2 & Reply::Snapshot carries gen 2!
        let log2 = dir.path().join("gen2.log");
        let (w2, rx2) = make_worker(&log2);
        let Reply::Snapshot(switch_snap) = session.finish_backend_switch(
            crate::colab::KernelBackend::Local,
            Some((w2, None)),
            "desktop",
        ) else {
            panic!("expected Snapshot from finish_backend_switch");
        };
        assert_eq!(switch_snap.kernel_generation, 2);
        // Delayed update from gen=1 ignored!
        assert_eq!(
            session
                .request(
                    Request::WidgetUpdate {
                        widget_id: "w1".into(),
                        value: serde_json::json!(888),
                        client_id: Some("c1".into()),
                        sequence: Some(1),
                        kernel_generation: Some(1),
                    },
                    "desktop",
                )
                .unwrap(),
            Reply::Ok
        );
        assert!(session.widget_update_sequences.is_empty());

        // 3. WorkerEvent::Disconnected (even when active.is_none() && order.is_empty()) increments
        //    kernel_generation 2 -> 3, emits `worker_lost`, invalidates replay, clears sequences,
        //    and rejects delayed gen=2 updates!
        let seq_before_disc = session.sequence;
        let gen_before_disc = session.worker_generation;
        session.on_worker(gen_before_disc, WorkerEvent::Disconnected("boom".into()));
        assert_eq!(session.snapshot().kernel_generation, 3);
        assert!(
            session.sequence > seq_before_disc,
            "idle WorkerEvent::Disconnected must emit worker_lost event"
        );
        assert!(
            matches!(session.read_stream(seq_before_disc), stream::Batch::Projection(p) if p.state.kernel_generation == 3),
            "replay invalidation after disconnect must deliver Projection with kernel_generation=3"
        );
        let log3 = dir.path().join("gen3.log");
        let (w3, rx3) = make_worker(&log3);
        session.install_worker(w3);
        assert_eq!(
            session
                .request(
                    Request::WidgetUpdate {
                        widget_id: "w1".into(),
                        value: serde_json::json!(777),
                        client_id: Some("c1".into()),
                        sequence: Some(1),
                        kernel_generation: Some(2),
                    },
                    "desktop",
                )
                .unwrap(),
            Reply::Ok
        );
        assert!(session.widget_update_sequences.is_empty());

        // Current gen=3 update IS forwarded!
        assert_eq!(
            session
                .request(
                    Request::WidgetUpdate {
                        widget_id: "w1".into(),
                        value: serde_json::json!(333),
                        client_id: Some("c1".into()),
                        sequence: Some(1),
                        kernel_generation: Some(3),
                    },
                    "desktop",
                )
                .unwrap(),
            Reply::Ok
        );
        session.worker.as_ref().unwrap().inspect_vars("f3").unwrap();
        assert!(matches!(
            rx3.recv_timeout(Duration::from_secs(5)).unwrap(),
            WorkerEvent::Variables { .. }
        ));
        drop(rx1);
        drop(rx2);
        assert!(!log1.exists(), "gen=0 update must not reach gen=1 worker");
        assert!(!log2.exists(), "gen=1 update must not reach gen=2 worker");
        let forwarded_3: Vec<Value> = fs::read_to_string(&log3)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            forwarded_3,
            vec![serde_json::json!({"widget_id": "w1", "value": 333})]
        );
    }

    #[test]
    fn sync_capture_publication_failure_uses_tracked_remote_cleanup_for_delayed_confirm_and_worker_replacement()
     {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);
        session.notebook.cells.push(StoredCell::new("x = 1".into()));
        let cell_id = session.notebook.cells[0].id.clone();
        session.revisions.insert(cell_id.clone(), 1);
        session.init_family().unwrap();

        let runtime_name = "runtimes/sync-comp-rt";
        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: runtime_name.into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: Some("k-sync".into()),
        };
        session.backend = colab_backend.clone();

        let manifest_sha = "e".repeat(64);
        let script = format!(
            r#"
import json, os, socket, sys
def send(sock, obj):
    sock.sendall((json.dumps(obj) + "\n").encode("utf-8"))
with socket.socket(fileno=int(sys.argv[1])) as sock:
    send(sock, {{"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}})
    with sock.makefile("rb") as ch:
        while line := ch.readline():
            msg = json.loads(line)
            if msg.get("command") == "checkpoint_capture":
                send(sock, {{
                    "event": "checkpoint",
                    "request_id": msg["request_id"],
                    "result": {{
                        "checkpoint_id": msg["checkpoint_id"],
                        "manifest_sha256": "{manifest_sha}",
                        "size_bytes": 128
                    }},
                    "error": None
                }})
"#
        );
        let spawn_worker = || {
            let (wtx, _wrx) = mpsc::channel();
            Worker::start_with_script(&real_py, dir.path(), &script, wtx).unwrap()
        };

        let run_id = "run-sync-cap".to_owned();
        session.runs.insert(
            run_id.clone(),
            Run {
                id: run_id.clone(),
                cell: Some(cell_id),
                revision: Some(1),
                source: "x = 1".into(),
                actor: "cli".into(),
                started: true,
                outcome: Some(Outcome::Succeeded),
                outputs: Vec::new(),
                duration_ms: Some(1),
            },
        );
        session.branch.last = Some(run_id);
        session.worker_generation = 1;
        session.install_worker(spawn_worker());

        // (A) Sync capture publication failure -> uses tracked `in_flight_remote_capture_cleanups`,
        //     handles delayed confirmation AFTER timeout cleanly!
        let family_path = session.branch.dir_for_test().join("family.json");
        storage::inject_pre_persist_write_fault(family_path.clone());
        let err = session.capture_inputs(&["x".into()]).err().unwrap();
        assert!(!err.message.is_empty());
        assert_eq!(session.in_flight_remote_capture_cleanups.len(), 1);
        let (req_1, cp_1) = session
            .in_flight_remote_capture_cleanups
            .iter()
            .next()
            .map(|(k, v)| (k.clone(), v.checkpoint_id.clone()))
            .unwrap();
        assert!(
            session
                .unresolved_remote_capture_cleanups
                .contains_key(&cp_1)
        );

        // Expire cleanup past timeout -> retained in unresolved & expired tracking!
        session
            .in_flight_remote_capture_cleanups
            .get_mut(&req_1)
            .unwrap()
            .deadline = Instant::now() - Duration::from_secs(1);
        assert!(session.expire_worker_rpcs());
        assert!(session.in_flight_remote_capture_cleanups.is_empty());
        assert!(
            session
                .unresolved_remote_capture_cleanups
                .contains_key(&cp_1)
        );

        // Delayed confirmation arrives past timeout -> completes and clears cleanup cleanly!
        session.on_worker(
            1,
            WorkerEvent::Checkpoint {
                request_id: req_1,
                result: serde_json::json!({"checkpoint_id": cp_1}),
                error: None,
            },
        );
        assert!(
            session.unresolved_remote_capture_cleanups.is_empty(),
            "delayed delete confirmation past timeout must clear tracked sync cleanup"
        );

        // (B) Second sync publication failure -> worker replacement dispatches retry & clears!
        storage::inject_pre_persist_write_fault(family_path);
        let _ = session.capture_inputs(&["x".into()]).err().unwrap();
        let cp_2 = session
            .unresolved_remote_capture_cleanups
            .keys()
            .next()
            .cloned()
            .unwrap();
        assert_eq!(session.in_flight_remote_capture_cleanups.len(), 1);

        let _ = session.finish_backend_switch(colab_backend, Some((spawn_worker(), None)), "cli");
        let new_gen = session.worker_generation;
        let retry_req = session
            .in_flight_remote_capture_cleanups
            .iter()
            .find(|(_, c)| c.worker_generation == new_gen && c.checkpoint_id == cp_2)
            .map(|(k, _)| k.clone())
            .expect("replacement worker must dispatch retry for sync publication cleanup");
        session.on_worker(
            new_gen,
            WorkerEvent::Checkpoint {
                request_id: retry_req,
                result: serde_json::json!({"checkpoint_id": cp_2}),
                error: None,
            },
        );
        assert!(session.unresolved_remote_capture_cleanups.is_empty());
    }

    #[test]
    fn child_session_does_not_resurrect_or_retry_remote_cleanup_completed_by_parent() {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let nb_path = dir.path().join("parent_child_cleanup.tb");
        let mut nb = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut nb).unwrap();

        let (ptx, prx) = mpsc::channel();
        let mut parent = dummy_session_with(dir.path(), Some(nb_path.clone()), ptx);
        parent.init_family().unwrap();

        let runtime_name = "runtimes/shared-cleanup-rt";
        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: runtime_name.into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: Some("k-shared".into()),
        };

        // Create a child branch node sharing `parent.branch.dir`!
        let family_path = parent.branch.dir_for_test().join("family.json");
        let origin_cp = "95555555555555555555555555555555";
        let child_id = "96666666666666666666666666666666";
        let frozen_path = parent.branch.dir_for_test().join(format!("{origin_cp}.tb"));
        let mut frozen = parent.notebook.clone();
        let ctx_hash = storage::write_notebook(&frozen_path, &mut frozen).unwrap();
        let child_dir = parent.branch.dir_for_test().join(child_id);
        fs::create_dir_all(&child_dir).unwrap();
        let child_nb_path = child_dir.join("notebook.tb");
        let mut child_nb = parent.notebook.clone();
        storage::write_notebook(&child_nb_path, &mut child_nb).unwrap();
        {
            let mut raw_family: Value = storage::read_optional(&family_path).unwrap().unwrap();
            let parent_id = raw_family["nodes"][0]["info"]["id"].clone();
            raw_family["points"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "info": {
                        "id": origin_cp,
                        "branch": parent_id,
                        "cell": parent.notebook.cells[0].id,
                        "run": "run-0",
                        "created_ms": 1,
                        "names": ["x"],
                        "size_bytes": 64,
                        "pinned": false,
                        "available": true,
                        "location": "Colab · T4",
                        "downloaded": false,
                        "colab": true
                    },
                    "manifest": "a".repeat(64),
                    "context_hash": ctx_hash,
                    "parent_hash": "b".repeat(64),
                    "backend": colab_backend,
                    "python": "/usr/bin/python3",
                    "pending_op": null
                }));
            raw_family["nodes"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "info": {
                        "id": child_id,
                        "name": "child",
                        "path": child_nb_path,
                        "parent": parent_id,
                        "checkpoint": origin_cp,
                        "inherited": 1,
                        "session": null,
                        "available": true,
                        "last_run": null,
                        "compute": "Colab · T4"
                    },
                    "marks": {},
                    "local_copy": null
                }));
            storage::write_json(&family_path, &raw_family).unwrap();
        }

        // 1. Parent records unresolved cleanup `cp_shared` on shared disk.
        let cp_shared = "97777777777777777777777777777777";
        let manifest_sha = "d".repeat(64);
        parent.record_unresolved_remote_capture_cleanup(UnresolvedRemoteCaptureCleanup {
            checkpoint_id: cp_shared.into(),
            runtime_name: runtime_name.into(),
            manifest_sha256: manifest_sha.clone(),
        });
        let sidecar = parent
            .branch
            .dir_for_test()
            .join("remote_capture_cleanups.json");
        assert!(sidecar.is_file());

        // 2. Two child sessions start while `cp_shared` is on disk (loading untouched shared copy).
        let (c1_tx, c1_rx) = mpsc::channel();
        let mut child1 = dummy_session_with(dir.path(), Some(child_nb_path.clone()), c1_tx);
        assert!(
            child1
                .unresolved_remote_capture_cleanups
                .contains_key(cp_shared)
        );
        assert!(child1.dirty_remote_capture_cleanups.is_empty());

        let (c2_tx, c2_rx) = mpsc::channel();
        let mut child2 = dummy_session_with(dir.path(), Some(child_nb_path), c2_tx);
        assert!(
            child2
                .unresolved_remote_capture_cleanups
                .contains_key(cp_shared)
        );
        assert!(child2.dirty_remote_capture_cleanups.is_empty());

        // 3. Parent completes `cp_shared` -> removes record from shared disk!
        parent.complete_remote_capture_cleanup(cp_shared, runtime_name, &manifest_sha);
        assert!(
            !sidecar.exists(),
            "parent completion must remove shared cleanup file"
        );

        // 4. Child 1 shuts down -> MUST NOT resurrect `cp_shared` back onto disk!
        child1.finish_shutdown(c1_rx, Duration::from_millis(200));
        assert!(
            !sidecar.exists(),
            "child shutdown MUST NOT restore cleanup record already completed by parent"
        );

        // 5. Child 2 installs a worker on the same Colab runtime -> reconciles against shared
        //    locked file, drops stale loaded entry, sends ZERO delete RPCs, and does not resurrect!
        let child_log = dir.path().join("child2_deletes.log");
        let log_script = format!(
            r#"
import json, os, socket, sys
def send(sock, obj):
    sock.sendall((json.dumps(obj) + "\n").encode("utf-8"))
with socket.socket(fileno=int(sys.argv[1])) as sock:
    send(sock, {{"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}})
    with sock.makefile("rb") as ch:
        while line := ch.readline():
            msg = json.loads(line)
            if str(msg.get("command", "")).startswith("checkpoint_"):
                with open(r"{}", "a") as fh:
                    fh.write(json.dumps(msg) + "\n")
            elif msg.get("command") == "inspect_vars":
                send(sock, {{"event": "variables", "request_id": msg["request_id"], "variables": []}})
"#,
            child_log.display()
        );
        let (wtx, wrx) = mpsc::channel();
        let worker = Worker::start_with_script(&real_py, dir.path(), &log_script, wtx).unwrap();
        child2.backend = colab_backend;
        child2.worker_generation = 1;
        child2.install_worker(worker);
        assert!(
            child2.unresolved_remote_capture_cleanups.is_empty(),
            "child must drop stale loaded cleanup after reconciling against shared disk"
        );
        assert!(child2.in_flight_remote_capture_cleanups.is_empty());
        child2
            .worker
            .as_ref()
            .unwrap()
            .inspect_vars("flush-child2")
            .unwrap();
        assert!(matches!(
            wrx.recv_timeout(Duration::from_secs(5)).unwrap(),
            WorkerEvent::Variables { .. }
        ));
        assert!(
            !child_log.exists(),
            "child must send ZERO redundant delete commands for parent-completed cleanup"
        );
        child2.finish_shutdown(c2_rx, Duration::from_millis(200));
        assert!(!sidecar.exists());

        // 6. A locally-created record whose earlier write FAILED (`dirty`) IS persisted on shutdown!
        let cp_dirty = "98888888888888888888888888888888";
        fs::create_dir_all(&sidecar).unwrap();
        parent.record_unresolved_remote_capture_cleanup(UnresolvedRemoteCaptureCleanup {
            checkpoint_id: cp_dirty.into(),
            runtime_name: runtime_name.into(),
            manifest_sha256: manifest_sha.clone(),
        });
        assert!(parent.dirty_remote_capture_cleanups.contains(cp_dirty));
        fs::remove_dir(&sidecar).unwrap();
        parent.finish_shutdown(prx, Duration::from_millis(200));
        let persisted: Vec<UnresolvedRemoteCaptureCleanup> = storage::read_optional(&sidecar)
            .unwrap()
            .unwrap_or_default();
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].checkpoint_id, cp_dirty);
    }

    #[test]
    fn drive_pull_u64_max_post_replace_overflow_commits_hash_locks_session_and_returns_committed_with_error()
     {
        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("u64_max_pull.ipynb");
        let mut cell = StoredCell::new("x = 'base'".into());
        cell.id = "c-u64-max".into();
        cell.set_source_revision(u64::MAX);
        let mut initial_nb = Notebook {
            cells: vec![cell.clone()],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial_nb).unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);
        assert_eq!(session.revisions["c-u64-max"], u64::MAX);
        assert_eq!(session.highest_cell_revisions["c-u64-max"], u64::MAX);

        // Attach an editor with a local draft so we verify conflict preserves local drafts.
        session.attach("desktop", ActorKind::Mac).unwrap();
        session
            .request(
                Request::Draft {
                    draft: Some(Draft {
                        cell: Some("c-u64-max".into()),
                        base_revision: Some(u64::MAX),
                        base: "x = 'base'".into(),
                        source: "x = 'my_local_draft'".into(),
                    }),
                },
                "desktop",
            )
            .unwrap();

        // Remote notebook keeps the SAME source for `c-u64-max` so pre-commit revision computation
        // succeeds (`incoming_rev <= u64::MAX` with no change preserves `u64::MAX` without bump!).
        let mut remote_cell = StoredCell::new("x = 'base'".into());
        remote_cell.id = "c-u64-max".into();
        remote_cell.set_source_revision(1);
        let remote_nb = Notebook {
            cells: vec![remote_cell],
            ..Notebook::default()
        };
        let staged = crate::drive::test_stage_drive_pull(&nb_path, &remote_nb, "rev-2").unwrap();

        // External concurrent write AFTER `write_atomic_checked` replaces `c-u64-max` with DIFFERENT
        // source at rev 1 -> triggers `u64::MAX` overflow inside `reload_after_drive_pull`!
        let mut ext_cell = StoredCell::new("x = 'external_concurrent_write'".into());
        ext_cell.id = "c-u64-max".into();
        ext_cell.set_source_revision(1);
        let ext_nb = Notebook {
            cells: vec![ext_cell],
            ..Notebook::default()
        };
        let ext_bytes = crate::ipynb::build_ipynb_bytes(&ext_nb).unwrap();
        let expected_disk_hash = storage::digest(&ext_bytes);

        let abs_nb = storage::absolute(&nb_path).unwrap();
        storage::inject_post_persist_sync_fault(abs_nb.clone());
        crate::drive::inject_post_replace_external_write(abs_nb, ext_bytes);

        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        session.drive_sync_in_flight = true;
        let expected_rev = session.revision;
        let expected_hash = session.file_hash.clone();
        let expected_draft_gen = session.draft_generation;
        session.on_async(AsyncResult::DrivePull {
            actor: "desktop".into(),
            path: nb_path,
            discard_local: true,
            expected_revision: expected_rev,
            expected_file_hash: expected_hash,
            expected_draft_generation: expected_draft_gen,
            result: Ok(staged),
            respond: resp_tx,
        });

        let reply = resp_rx.recv().unwrap();
        let Reply::DriveSyncCommittedWithError { outcome, message } = reply else {
            panic!(
                "expected DriveSyncCommittedWithError on u64::MAX post-replace overflow, got {reply:?}"
            );
        };
        assert!(outcome.conflict, "conflict state must be preserved");
        assert_eq!(outcome.drive.state, crate::drive::DriveSyncState::Conflict);
        assert!(message.contains("u64::MAX"), "{message}");
        assert!(message.contains("reopen"), "{message}");
        assert_eq!(
            session.file_hash.as_deref(),
            Some(expected_disk_hash.as_str()),
            "session.file_hash MUST record actual disk hash of the replaced file"
        );
        assert!(
            session.drafts.contains_key("desktop"),
            "local draft must be preserved on conflict"
        );
        assert!(
            session.reopen_required.is_some(),
            "session must be marked as requiring reopen"
        );

        // Further Edit, Run, Save, DriveSync, and WidgetUpdate MUST ALL be blocked until reopened!
        let edit_err = session
            .request(
                Request::Edit {
                    cell: "c-u64-max".into(),
                    revision: u64::MAX,
                    source: "x = 'blocked'".into(),
                    run: None,
                },
                "desktop",
            )
            .unwrap_err();
        assert_eq!(edit_err.cause, Some(ErrorCause::FileChanged));

        let run_err = session
            .request(
                Request::Run {
                    cell: "c-u64-max".into(),
                    revision: u64::MAX,
                    request_id: "run-blocked".into(),
                },
                "desktop",
            )
            .unwrap_err();
        assert_eq!(run_err.cause, Some(ErrorCause::FileChanged));

        let save_err = session
            .request(
                Request::Save {
                    revision: session.revision,
                    path: None,
                    overwrite: false,
                    strip_outputs: false,
                },
                "desktop",
            )
            .unwrap_err();
        assert_eq!(save_err.cause, Some(ErrorCause::FileChanged));

        let widget_err = session
            .request(
                Request::WidgetUpdate {
                    widget_id: "w1".into(),
                    value: serde_json::json!(1),
                    client_id: Some("c1".into()),
                    sequence: Some(1),
                    kernel_generation: Some(0),
                },
                "desktop",
            )
            .unwrap_err();
        assert_eq!(widget_err.cause, Some(ErrorCause::FileChanged));

        let (ds_tx, ds_rx) = mpsc::sync_channel(1);
        assert!(
            session
                .try_defer_async_request(
                    &Request::DriveSync {
                        force: false,
                        pull: false,
                        discard_local: false,
                        expected_revision: None,
                        expected_draft_generation: None,
                        expected_file_id: None,
                        operation_id: None,
                    },
                    "desktop",
                    ds_tx,
                    None,
                )
                .is_none()
        );
        assert!(matches!(
            ds_rx.recv().unwrap(),
            Reply::Error {
                cause: Some(ErrorCause::FileChanged),
                ..
            }
        ));

        // Stop --force STILL works so user can close & reopen!
        assert_eq!(
            session
                .request(Request::Stop { force: true }, "desktop")
                .unwrap(),
            Reply::Ok
        );
    }

    #[test]
    fn session_state_and_failed_stale_push_reflect_authoritative_relinked_drive_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let nb_path = storage::absolute(&dir.path().join("relinked_session.ipynb")).unwrap();
        let mut nb = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        let sha = storage::write_notebook(&nb_path, &mut nb).unwrap();

        crate::drive::save_manifest(
            &nb_path,
            &crate::drive::DriveSyncManifest {
                file_id: "1OldFileA0000001".into(),
                name: "old_a.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-a1".into()),
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: Some(sha.clone()),
                conflict: false,
                conflict_message: None,
            },
        )
        .unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);
        assert_eq!(
            session
                .snapshot()
                .drive
                .as_ref()
                .map(|d| d.file_id.as_str()),
            Some("1OldFileA0000001")
        );

        // External `push_local_notebook` relinks `.drive.json` to file B!
        crate::drive::save_manifest(
            &nb_path,
            &crate::drive::DriveSyncManifest {
                file_id: "1NewFileB0000002".into(),
                name: "new_b.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-b1".into()),
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: Some(sha),
                conflict: false,
                conflict_message: None,
            },
        )
        .unwrap();

        // Session::state() / Snapshot immediately reflects authoritative file B metadata!
        assert_eq!(
            session
                .snapshot()
                .drive
                .as_ref()
                .map(|d| d.file_id.as_str()),
            Some("1NewFileB0000002")
        );

        // A stale DrivePush error for file A also updates `session.drive` to file B!
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        session.drive_sync_in_flight = true;
        session.on_async(AsyncResult::DrivePush {
            actor: "desktop".into(),
            path: nb_path,
            result: Err(anyhow::anyhow!("relink conflict")),
            respond: resp_tx,
        });
        assert!(matches!(resp_rx.recv().unwrap(), Reply::Error { .. }));
        assert_eq!(
            session.drive.as_ref().map(|d| d.file_id.as_str()),
            Some("1NewFileB0000002")
        );
    }

    #[test]
    fn checkpoint_capture_download_late_cleanup_and_delayed_delete_respect_op_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("cp_op_deadline.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
        session.init_family().unwrap();

        let family_path = session.branch.dir_for_test().join("family.json");
        let family_lock_path = session.branch.dir_for_test().join("family.lock");
        let budget_lock_path = session
            .branch
            .dir_for_test()
            .parent()
            .unwrap()
            .join("budget.lock");

        let cp_cap = "a1111111111111111111111111111111";
        let cp_dl = "a2222222222222222222222222222222";
        let cp_late = "a3333333333333333333333333333333";
        let cp_del = "a4444444444444444444444444444444";
        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/op-deadline-rt".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: Some("k-dl".into()),
        };
        session.backend = colab_backend.clone();

        let add_point = |cp_id: &str, pending_op: Value| {
            let frozen_path = session.branch.dir_for_test().join(format!("{cp_id}.tb"));
            let mut frozen = session.notebook.clone();
            let ctx_hash = storage::write_notebook(&frozen_path, &mut frozen).unwrap();
            let mut raw_family: Value = storage::read_optional(&family_path).unwrap().unwrap();
            let branch_id = raw_family["nodes"][0]["info"]["id"].clone();
            raw_family["points"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "info": {
                        "id": cp_id,
                        "branch": branch_id,
                        "cell": session.notebook.cells[0].id,
                        "run": "run-1",
                        "created_ms": 1,
                        "names": ["x"],
                        "size_bytes": 64,
                        "pinned": false,
                        "available": true,
                        "location": "Colab · T4",
                        "downloaded": false,
                        "colab": true
                    },
                    "manifest": "c".repeat(64),
                    "context_hash": ctx_hash,
                    "parent_hash": "d".repeat(64),
                    "backend": colab_backend,
                    "python": "/usr/bin/python3",
                    "pending_op": pending_op
                }));
            storage::write_json(&family_path, &raw_family).unwrap();
        };
        add_point(
            cp_dl,
            serde_json::json!({"kind": "downloading", "session": session.config.id, "unresolved": false}),
        );
        add_point(cp_late, Value::Null);
        add_point(
            cp_del,
            serde_json::json!({"kind": "deleting", "session": session.config.id, "unresolved": true}),
        );
        session.branch.mark_unresolved_delete(cp_del);

        // 1. Capture publication under held `budget.lock` respects `op_deadline` and retains remote cleanup!
        let held_budget = storage::lock(&budget_lock_path).unwrap();
        let pending_cap = branches::PendingCapture {
            checkpoint_id: cp_cap.into(),
            cell: session.notebook.cells[0].id.clone(),
            run: "run-1".into(),
            names: vec!["x".into()],
            frozen_cells: session.notebook.cells.clone(),
            parent_hash: "e".repeat(64),
            backend: colab_backend.clone(),
            review: None,
        };
        let manifest_sha = "f".repeat(64);
        let t0 = Instant::now();
        let cap_reply = session.finish_async_capture(
            pending_cap,
            serde_json::json!({
                "checkpoint_id": cp_cap,
                "manifest_sha256": manifest_sha,
                "size_bytes": 64
            }),
            None,
            Some(Instant::now() + Duration::from_millis(70)),
        );
        assert!(
            t0.elapsed() < Duration::from_millis(600),
            "capture commit must timeout at op_deadline instead of blocking on budget.lock: {:?}",
            t0.elapsed()
        );
        assert!(matches!(
            cap_reply,
            Reply::Error {
                code,
                cause: Some(ErrorCause::Disconnected),
                ..
            } if code == "unavailable"
        ));
        assert!(
            session
                .unresolved_remote_capture_cleanups
                .contains_key(cp_cap),
            "timed-out Colab capture publication must retain unresolved remote cleanup"
        );
        drop(held_budget);

        // 2. Download commit + rollback under held `family.lock` respects `op_deadline`, removes
        //    local downloaded data, and defers catalog pending_op clear until lock frees!
        let dl_dir = session.branch.data().join(cp_dl);
        fs::create_dir_all(&dl_dir).unwrap();
        fs::write(dl_dir.join("data.bin"), b"partial").unwrap();
        let held_family = storage::lock(&family_lock_path).unwrap();
        let t1 = Instant::now();
        let dl_reply = session.finish_async_download(
            cp_dl,
            serde_json::json!({"checkpoint_id": cp_dl}),
            None,
            Some(Instant::now() + Duration::from_millis(70)),
        );
        assert!(
            t1.elapsed() < Duration::from_millis(600),
            "download commit + rollback must respect op_deadline under held family.lock: {:?}",
            t1.elapsed()
        );
        assert!(matches!(
            dl_reply,
            Reply::Error {
                code,
                cause: Some(ErrorCause::Disconnected),
                ..
            } if code == "unavailable"
        ));
        assert!(!dl_dir.exists(), "rollback must remove local download data");

        // 3. Late expired download cleanup under held `family.lock` returns immediately & defers dir removal!
        let late_dir = session.branch.data().join(cp_late);
        fs::create_dir_all(&late_dir).unwrap();
        fs::write(late_dir.join("late.bin"), b"late-bytes").unwrap();
        let t2 = Instant::now();
        session.handle_expired_checkpoint_event(
            ExpiredCheckpointOp::Download {
                checkpoint_id: cp_late.into(),
                worker_generation: 1,
                deadline: Instant::now() - Duration::from_millis(10),
            },
            serde_json::json!({"checkpoint_id": cp_late}),
            None,
        );
        assert!(
            t2.elapsed() < Duration::from_millis(400),
            "late download cleanup must defer immediately when family.lock is busy past deadline: {:?}",
            t2.elapsed()
        );
        assert!(
            late_dir.exists(),
            "late dir must not be removed without verifying catalog under lock"
        );

        // 4. Delayed deletion FAILURE under held `family.lock` returns immediately & preserves unresolved delete!
        let t3 = Instant::now();
        session.handle_expired_checkpoint_event(
            ExpiredCheckpointOp::Delete {
                checkpoint_id: cp_del.into(),
                worker_generation: 1,
                deadline: Instant::now() - Duration::from_millis(10),
            },
            Value::Null,
            Some("remote 503".into()),
        );
        assert!(
            t3.elapsed() < Duration::from_millis(400),
            "delayed delete failure must not block past op_deadline on held family.lock: {:?}",
            t3.elapsed()
        );
        drop(held_family);

        // Once family.lock releases, reconcile clears deferred download pending_op AND removes late dir!
        session
            .branch
            .reconcile_unresolved_deletes(&session.config.root, &session.config.id, None)
            .unwrap();
        assert!(
            !late_dir.exists(),
            "deferred late download dir must be removed once catalog lock is available"
        );
        let raw_after: Value = storage::read_optional(&family_path).unwrap().unwrap();
        let dl_point = raw_after["points"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["info"]["id"] == cp_dl)
            .unwrap();
        assert!(
            dl_point["pending_op"].is_null(),
            "deferred download pending_op clear must commit once unlocked"
        );

        // 5. Confirmed delayed remote delete reconciliation MUST STILL remove the checkpoint!
        session.handle_expired_checkpoint_event(
            ExpiredCheckpointOp::Delete {
                checkpoint_id: cp_del.into(),
                worker_generation: 1,
                deadline: Instant::now() - Duration::from_millis(10),
            },
            serde_json::json!({"checkpoint_id": cp_del}),
            None,
        );
        let raw_final: Value = storage::read_optional(&family_path).unwrap().unwrap();
        assert!(
            raw_final["points"]
                .as_array()
                .unwrap()
                .iter()
                .all(|p| p["info"]["id"] != cp_del),
            "confirmed delayed remote deletion must still reconcile and remove catalog entry"
        );
    }

    #[test]
    fn checkpoint_reconnect_interpreter_discovery_uses_remaining_op_deadline() {
        use crate::branches::BranchRequest;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("reconnect_py_deadline.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();

        // Slow fake Python interpreter that sleeps 5s — far longer than the 250ms op_deadline
        // and much shorter than the old hardcoded 15s timeout!
        let slow_py = dir.path().join("slow_python.sh");
        fs::write(&slow_py, "#!/bin/sh\nsleep 5\n").unwrap();
        fs::set_permissions(&slow_py, fs::Permissions::from_mode(0o700)).unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
        session.config.explicit_python = Some(slow_py.clone());
        session.config.python = slow_py;
        session.python_verified = false;
        session.init_family().unwrap();

        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/reconnect-py-rt".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: None,
        };
        session.backend = colab_backend.clone();
        let cp_id = "b1111111111111111111111111111111";
        let family_path = session.branch.dir_for_test().join("family.json");
        let frozen_path = session.branch.dir_for_test().join(format!("{cp_id}.tb"));
        let mut frozen = session.notebook.clone();
        let ctx_hash = storage::write_notebook(&frozen_path, &mut frozen).unwrap();
        let mut raw_family: Value = storage::read_optional(&family_path).unwrap().unwrap();
        let branch_id = raw_family["nodes"][0]["info"]["id"].clone();
        raw_family["points"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "info": {
                    "id": cp_id,
                    "branch": branch_id,
                    "cell": session.notebook.cells[0].id,
                    "run": "run-1",
                    "created_ms": 1,
                    "names": ["x"],
                    "size_bytes": 64,
                    "pinned": false,
                    "available": true,
                    "location": "Colab · T4",
                    "downloaded": false,
                    "colab": true
                },
                "manifest": "a".repeat(64),
                "context_hash": ctx_hash,
                "parent_hash": "b".repeat(64),
                "backend": colab_backend,
                "python": "/usr/bin/python3",
                "pending_op": null
            }));
        storage::write_json(&family_path, &raw_family).unwrap();

        // Worker is None -> DownloadCheckpoint needs reconnect -> interpreter verification MUST
        // abort within the remaining 250ms op_deadline instead of using a fresh 15s timeout!
        let start = Instant::now();
        let err = session
            .start_deferred_branch_op(
                &BranchRequest::DownloadCheckpoint {
                    checkpoint: cp_id.into(),
                },
                "cli",
                Instant::now() + Duration::from_millis(250),
            )
            .err()
            .expect("slow interpreter probe must fail at op_deadline");
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "reconnect interpreter discovery must honor remaining op_deadline, took {elapsed:?}"
        );
        assert_eq!(err.code, "unavailable");
        assert!(err.message.contains("timed out"), "{}", err.message);

        // Same for DeleteCheckpoint reconnect path!
        let start_del = Instant::now();
        let err_del = session
            .start_deferred_branch_op(
                &BranchRequest::DeleteCheckpoint {
                    checkpoint: cp_id.into(),
                },
                "cli",
                Instant::now() + Duration::from_millis(250),
            )
            .err()
            .expect("delete reconnect interpreter probe must fail at op_deadline");
        let elapsed_del = start_del.elapsed();
        assert!(
            elapsed_del < Duration::from_secs(2),
            "delete reconnect interpreter discovery must honor remaining op_deadline, took {elapsed_del:?}"
        );
        assert_eq!(err_del.code, "unavailable");
        assert!(err_del.message.contains("timed out"), "{}", err_del.message);
    }

    #[test]
    fn stop_replies_immediately_under_held_catalog_and_queue_locks_then_finishes_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("stop_under_locks.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
        session.init_family().unwrap();

        // Reserve a real branch queue lease so `queue.lock` would block old `branch.slot(..., false)`.
        assert!(session.branch.slot(&session.config, true).unwrap());
        let lease_path = session
            .branch
            .dir_for_test()
            .join(format!("{}.lease", session.config.id));
        let queue_lock_path = session.branch.dir_for_test().join("queue.lock");
        let family_path = session.branch.dir_for_test().join("family.json");
        let family_lock_path = session.branch.dir_for_test().join("family.lock");

        let cp_del = "c1111111111111111111111111111111";
        let cp_dl = "c2222222222222222222222222222222";
        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/stop-locks-rt".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: Some("k-sl".into()),
        };
        session.backend = colab_backend.clone();
        let mut raw_family: Value = storage::read_optional(&family_path).unwrap().unwrap();
        let branch_id = raw_family["nodes"][0]["info"]["id"].clone();
        for (cp_id, kind) in [(cp_del, "deleting"), (cp_dl, "downloading")] {
            let frozen_path = session.branch.dir_for_test().join(format!("{cp_id}.tb"));
            let mut frozen = session.notebook.clone();
            let ctx_hash = storage::write_notebook(&frozen_path, &mut frozen).unwrap();
            raw_family["points"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "info": {
                        "id": cp_id,
                        "branch": branch_id,
                        "cell": session.notebook.cells[0].id,
                        "run": "run-1",
                        "created_ms": 1,
                        "names": ["x"],
                        "size_bytes": 64,
                        "pinned": false,
                        "available": true,
                        "location": "Colab · T4",
                        "downloaded": false,
                        "colab": true
                    },
                    "manifest": "a".repeat(64),
                    "context_hash": ctx_hash,
                    "parent_hash": "b".repeat(64),
                    "backend": colab_backend,
                    "python": "/usr/bin/python3",
                    "pending_op": {"kind": kind, "session": session.config.id, "unresolved": false}
                }));
        }
        storage::write_json(&family_path, &raw_family).unwrap();

        let (del_resp_tx, del_resp_rx) = mpsc::sync_channel(1);
        let (dl_resp_tx, dl_resp_rx) = mpsc::sync_channel(1);
        session.pending_worker_rpcs.insert(
            "req-del-stop".into(),
            PendingWorkerRpc {
                kind: WorkerRpcKind::CheckpointDelete {
                    checkpoint_id: cp_del.into(),
                },
                recipient: WorkerRpcRecipient::Client(del_resp_tx),
                deadline: Instant::now() + CHECKPOINT_OP_TIMEOUT,
            },
        );
        session.pending_worker_rpcs.insert(
            "req-dl-stop".into(),
            PendingWorkerRpc {
                kind: WorkerRpcKind::CheckpointDownload {
                    checkpoint_id: cp_dl.into(),
                },
                recipient: WorkerRpcRecipient::Client(dl_resp_tx),
                deadline: Instant::now() + CHECKPOINT_OP_TIMEOUT,
            },
        );

        // Hold BOTH `family.lock` (catalog lock) AND `queue.lock` externally!
        let held_family = storage::lock(&family_lock_path).unwrap();
        let held_queue = storage::lock(&queue_lock_path).unwrap();

        let (stop_tx, stop_rx) = mpsc::sync_channel(1);
        let (sent_tx, sent_rx) = mpsc::channel();
        let _ = sent_tx.send(());
        let (shutdown_done_tx, shutdown_done_rx) = mpsc::channel();
        let session_thread = thread::spawn(move || {
            session.handle_request_message_with_deadline(
                Envelope {
                    version: 1,
                    actor: "cli".into(),
                    request: Request::Stop { force: true },
                },
                stop_tx,
                sent_rx,
                None,
            );
            session.finish_shutdown(rx, Duration::from_millis(100));
            let _ = shutdown_done_tx.send(());
        });

        // Request::Stop MUST reply Reply::Ok IMMEDIATELY without blocking on held catalog/queue locks!
        let reply = stop_rx.recv_timeout(Duration::from_millis(500)).expect(
            "Request::Stop must reply immediately even while catalog.lock and queue.lock are held",
        );
        assert_eq!(reply, Reply::Ok);
        assert!(matches!(
            del_resp_rx
                .recv_timeout(Duration::from_millis(200))
                .unwrap(),
            Reply::Error { .. }
        ));
        assert!(matches!(
            dl_resp_rx.recv_timeout(Duration::from_millis(200)).unwrap(),
            Reply::Error { .. }
        ));
        // The OS lease file lock is ALREADY released in memory so sibling processes are unblocked!
        let lease_file = fs::File::open(&lease_path).unwrap();
        assert!(
            lease_file.try_lock_shared().is_ok(),
            "in-memory branch lease must already be released before Stop replies"
        );
        drop(lease_file);
        // finish_shutdown() waits cleanly on the held locks AFTER Reply::Ok!
        assert!(
            shutdown_done_rx
                .recv_timeout(Duration::from_millis(80))
                .is_err(),
            "finish_shutdown should wait for catalog/queue locks AFTER Stop replied"
        );

        drop(held_queue);
        drop(held_family);
        shutdown_done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("finish_shutdown must finish cleanly once locks are released");
        session_thread.join().unwrap();

        assert!(
            !lease_path.exists(),
            "finish_shutdown must clean up branch lease file after queue.lock releases"
        );
        let raw_after: Value = storage::read_optional(&family_path).unwrap().unwrap();
        let del_point = raw_after["points"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["info"]["id"] == cp_del)
            .unwrap();
        assert_eq!(del_point["pending_op"]["kind"], "deleting");
        assert_eq!(del_point["pending_op"]["unresolved"], true);
        let dl_point = raw_after["points"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["info"]["id"] == cp_dl)
            .unwrap();
        assert!(
            dl_point["pending_op"].is_null(),
            "download pending_op must be cleared in finish_shutdown once catalog.lock releases"
        );
    }

    #[test]
    fn stop_preserves_dispatched_delete_request_id_and_reconciles_queued_receipt_in_finish_shutdown()
     {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let nb_path = dir.path().join("stop_delete_drain.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx.clone());
        session.init_family().unwrap();

        let cp_del = "d1111111111111111111111111111111";
        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/stop-drain-del-rt".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: Some("k-sdd".into()),
        };
        session.backend = colab_backend.clone();
        let family_path = session.branch.dir_for_test().join("family.json");
        let frozen_path = session.branch.dir_for_test().join(format!("{cp_del}.tb"));
        let mut frozen = session.notebook.clone();
        let ctx_hash = storage::write_notebook(&frozen_path, &mut frozen).unwrap();
        let mut raw_family: Value = storage::read_optional(&family_path).unwrap().unwrap();
        let branch_id = raw_family["nodes"][0]["info"]["id"].clone();
        raw_family["points"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "info": {
                    "id": cp_del,
                    "branch": branch_id,
                    "cell": session.notebook.cells[0].id,
                    "run": "run-1",
                    "created_ms": 1,
                    "names": ["x"],
                    "size_bytes": 64,
                    "pinned": false,
                    "available": true,
                    "location": "Colab · T4",
                    "downloaded": false,
                    "colab": true
                },
                "manifest": "a".repeat(64),
                "context_hash": ctx_hash,
                "parent_hash": "b".repeat(64),
                "backend": colab_backend,
                "python": "/usr/bin/python3",
                "pending_op": {"kind": "deleting", "session": session.config.id, "unresolved": true}
            }));
        storage::write_json(&family_path, &raw_family).unwrap();

        let mock_script = r#"
import json, os, socket, sys
with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0"}) + "\n").encode("utf-8"))
    with sock.makefile("rb") as ch:
        while ch.readline():
            pass
"#;
        let (wtx, wrx) = mpsc::channel();
        let worker = Worker::start_with_script(&real_py, dir.path(), mock_script, wtx).unwrap();
        session.worker_generation = 1;
        session.install_worker(worker);
        session.spawn_worker_forwarder(1, wrx);

        let req_id = "req-dispatched-del-1".to_owned();
        let (del_resp_tx, _del_resp_rx) = mpsc::sync_channel(1);
        session.pending_worker_rpcs.insert(
            req_id.clone(),
            PendingWorkerRpc {
                kind: WorkerRpcKind::CheckpointDelete {
                    checkpoint_id: cp_del.into(),
                },
                recipient: WorkerRpcRecipient::Client(del_resp_tx),
                deadline: Instant::now() + CHECKPOINT_OP_TIMEOUT,
            },
        );
        session.branch.mark_unresolved_delete(cp_del);

        // Queue a confirmed remote deletion receipt right as `Request::Stop` arrives!
        tx.send(Message::Worker(
            1,
            WorkerEvent::Checkpoint {
                request_id: req_id.clone(),
                result: serde_json::json!({"checkpoint_id": cp_del}),
                error: None,
            },
        ))
        .unwrap();

        let (stop_tx, stop_rx) = mpsc::sync_channel(1);
        let (sent_tx, sent_rx) = mpsc::channel();
        let _ = sent_tx.send(());
        session.handle_request_message_with_deadline(
            Envelope {
                version: 1,
                actor: "cli".into(),
                request: Request::Stop { force: true },
            },
            stop_tx,
            sent_rx,
            None,
        );
        assert_eq!(stop_rx.recv().unwrap(), Reply::Ok);
        // Dispatched deletion request ID MUST still be retained in `expired_checkpoints`!
        assert!(
            session.expired_checkpoints.contains_key(&req_id),
            "Request::Stop must preserve dispatched deletion request ID through finish_shutdown drain"
        );

        drop(tx);
        session.finish_shutdown(rx, Duration::from_secs(2));

        let raw_after: Value = storage::read_optional(&family_path).unwrap().unwrap();
        assert!(
            raw_after["points"].as_array().unwrap().is_empty(),
            "finish_shutdown must drain queued confirmed delete receipt and remove checkpoint from family.json: {raw_after}"
        );
    }

    #[test]
    fn checkpoint_reconnect_task_tracked_canceled_and_joined_through_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let nb_path = dir.path().join("reconnect_track.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx.clone());
        session.init_family().unwrap();

        let cp_dl = "e1111111111111111111111111111111";
        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: "runtimes/reconnect-track-rt".into(),
            variant: "VARIANT_GPU".into(),
            accelerator: "T4".into(),
            shape: "SHAPE_STANDARD".into(),
            label: "Colab · T4".into(),
            kernel_id: None,
        };
        session.backend = colab_backend.clone();
        let family_path = session.branch.dir_for_test().join("family.json");
        let frozen_path = session.branch.dir_for_test().join(format!("{cp_dl}.tb"));
        let mut frozen = session.notebook.clone();
        let ctx_hash = storage::write_notebook(&frozen_path, &mut frozen).unwrap();
        let mut raw_family: Value = storage::read_optional(&family_path).unwrap().unwrap();
        let branch_id = raw_family["nodes"][0]["info"]["id"].clone();
        raw_family["points"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "info": {
                    "id": cp_dl,
                    "branch": branch_id,
                    "cell": session.notebook.cells[0].id,
                    "run": "run-1",
                    "created_ms": 1,
                    "names": ["x"],
                    "size_bytes": 64,
                    "pinned": false,
                    "available": true,
                    "location": "Colab · T4",
                    "downloaded": false,
                    "colab": true
                },
                "manifest": "a".repeat(64),
                "context_hash": ctx_hash,
                "parent_hash": "b".repeat(64),
                "backend": colab_backend,
                "python": "/usr/bin/python3",
                "pending_op": {"kind": "downloading", "session": session.config.id, "unresolved": false}
            }));
        storage::write_json(&family_path, &raw_family).unwrap();

        // Spawn a tracked reconnect task that waits until `cancel` is observed, then finishes
        // returning a live worker AFTER admission closed so `finish_shutdown()` must join the
        // thread, drop/retire that worker, and clear `pending_op` in `family.json`!
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = cancel.clone();
        let saw_cancel = Arc::new(AtomicBool::new(false));
        let saw_cancel_bg = saw_cancel.clone();
        let task_finished = Arc::new(AtomicBool::new(false));
        let task_finished_bg = task_finished.clone();
        let worker_pid = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let worker_pid_bg = worker_pid.clone();
        let commands_bg = tx.clone();
        let py_bg = real_py;
        let cwd_bg = dir.path().to_path_buf();
        let backend_bg = colab_backend;
        let (rc_resp_tx, rc_resp_rx) = mpsc::sync_channel(1);
        let handle = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !cancel_bg.load(Ordering::SeqCst) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            saw_cancel_bg.store(cancel_bg.load(Ordering::SeqCst), Ordering::SeqCst);
            // Simulate a worker that had ALREADY finished launching right as Stop closed admission.
            let mock_script = r#"
import json, os, socket, sys
with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0"}) + "\n").encode("utf-8"))
    with sock.makefile("rb") as ch:
        while ch.readline():
            pass
"#;
            let (wtx, wrx) = mpsc::channel();
            let worker = Worker::start_with_script(&py_bg, &cwd_bg, mock_script, wtx).unwrap();
            worker_pid_bg.store(worker.info().pid, Ordering::SeqCst);
            let _ = commands_bg.send(Message::Async(Box::new(
                AsyncResult::CheckpointWorkerReconnected {
                    action: branches::PendingReconnectCheckpoint::Download {
                        checkpoint_id: cp_dl.into(),
                        manifest: "a".repeat(64),
                    },
                    expected_generation: 0,
                    expected_backend: backend_bg,
                    deadline: Instant::now() + Duration::from_secs(10),
                    outcome: branches::ReconnectWorkerOutcome::Ready {
                        worker: Box::new(worker),
                        rx: wrx,
                        restored: false,
                    },
                    colab_probe: None,
                    respond: rc_resp_tx,
                },
            )));
            task_finished_bg.store(true, Ordering::SeqCst);
        });
        session.checkpoint_reconnect_in_flight = true;
        session.checkpoint_reconnect_cancel = Some(cancel);
        session.checkpoint_reconnect_task = Some(handle);

        let (stop_tx, stop_rx) = mpsc::sync_channel(1);
        let (sent_tx, sent_rx) = mpsc::channel();
        let _ = sent_tx.send(());
        let t0 = Instant::now();
        session.handle_request_message_with_deadline(
            Envelope {
                version: 1,
                actor: "cli".into(),
                request: Request::Stop { force: true },
            },
            stop_tx,
            sent_rx,
            None,
        );
        assert_eq!(stop_rx.recv().unwrap(), Reply::Ok);
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "Request::Stop must signal reconnect cancellation and reply immediately"
        );

        drop(tx);
        session.finish_shutdown(rx, Duration::from_secs(2));

        assert!(
            saw_cancel.load(Ordering::SeqCst),
            "Request::Stop must signal checkpoint_reconnect_cancel before replying"
        );
        assert!(
            task_finished.load(Ordering::SeqCst),
            "finish_shutdown must join the checkpoint reconnect thread"
        );
        assert!(matches!(
            rc_resp_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            Reply::Error { code, .. } if code == "conflict"
        ));
        assert!(
            session.worker.is_none(),
            "worker returned after admission closed must never be installed"
        );
        let pid = worker_pid.load(Ordering::SeqCst);
        assert!(pid > 0);
        // Verify the retired worker child process was actually reaped before finish_shutdown returned!
        let alive = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0;
        assert!(
            !alive,
            "worker returned after admission closed must be dropped/reaped before finish_shutdown exits (pid {pid})"
        );
        let raw_after: Value = storage::read_optional(&family_path).unwrap().unwrap();
        assert!(
            raw_after["points"][0]["pending_op"].is_null(),
            "deferred download clear from canceled reconnect must reconcile in finish_shutdown"
        );
    }

    #[test]
    fn drive_sync_pull_rejects_mismatched_expected_file_id_before_download() {
        let dir = tempfile::tempdir().unwrap();
        let nb_path = storage::absolute(&dir.path().join("expected_file_id.ipynb")).unwrap();
        let mut nb = Notebook {
            cells: vec![StoredCell::new("x = 'local'".into())],
            ..Notebook::default()
        };
        let sha = storage::write_notebook(&nb_path, &mut nb).unwrap();

        crate::drive::save_manifest(
            &nb_path,
            &crate::drive::DriveSyncManifest {
                file_id: "1FileBravoActual".into(),
                name: "bravo.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-b1".into()),
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: Some(sha),
                conflict: false,
                conflict_message: None,
            },
        )
        .unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        assert!(
            session
                .try_defer_async_request(
                    &Request::DriveSync {
                        force: false,
                        pull: true,
                        discard_local: true,
                        expected_revision: Some(session.revision),
                        expected_draft_generation: Some(session.draft_generation),
                        expected_file_id: Some("1FileAlphaConfirmed".into()),
                        operation_id: None,
                    },
                    "desktop",
                    resp_tx,
                    None,
                )
                .is_none()
        );
        let Reply::Error { code, message, .. } = resp_rx.recv().unwrap() else {
            panic!("expected conflict error for mismatched expected_file_id");
        };
        assert_eq!(code, "conflict");
        assert!(message.contains("1FileAlphaConfirmed"), "{message}");
        assert!(message.contains("1FileBravoActual"), "{message}");
        assert!(!session.drive_sync_in_flight);
        let (reloaded, _) = storage::read_notebook(&nb_path).unwrap();
        assert_eq!(reloaded.cells[0].source, "x = 'local'");
    }

    #[test]
    fn active_run_disconnect_emits_worker_lost_and_all_kernel_resets_clear_results() {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);
        let Reply::Cell(c1) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "x = 1".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!("expected cell");
        };

        let make_worker = || {
            let mock_script = r#"
import json, os, socket, sys
with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0"}) + "\n").encode("utf-8"))
    with sock.makefile("rb") as ch:
        while ch.readline():
            pass
"#;
            let (wtx, _wrx) = mpsc::channel();
            Worker::start_with_script(&real_py, dir.path(), mock_script, wtx).unwrap()
        };

        // 1. Active run disconnect MUST emit one `worker_lost` event preserving the active run ID
        //    AND clear `self.results` (marking cells `previous_session == true`)!
        session.worker_generation = 1;
        session.install_worker(make_worker());
        let run = session.enqueue(
            Some(c1.id.clone()),
            Some(c1.revision),
            "x = 1".into(),
            "cli",
        );
        session.pending.clear();
        session.active = Some(run.id.clone());
        session.runs.get_mut(&run.id).unwrap().started = true;
        session.results.insert(c1.id.clone(), c1.revision);

        let before_lost_count = session
            .events
            .iter()
            .filter(|e| e.event.kind == "worker_lost")
            .count();
        session.on_worker(
            1,
            WorkerEvent::Disconnected("worker crashed mid-run".into()),
        );
        let lost_events: Vec<_> = session
            .events
            .iter()
            .filter(|e| e.event.kind == "worker_lost")
            .collect();
        assert_eq!(
            lost_events.len(),
            before_lost_count + 1,
            "active-run WorkerEvent::Disconnected must emit exactly one worker_lost event"
        );
        assert_eq!(
            lost_events.last().unwrap().event.run.as_deref(),
            Some(run.id.as_str()),
            "worker_lost event must preserve affected active run ID"
        );
        assert!(
            session.results.is_empty(),
            "WorkerEvent::Disconnected must clear self.results"
        );
        assert!(
            session.snapshot().cells[0].previous_session,
            "cells with outputs must be marked previous_session after WorkerEvent::Disconnected"
        );

        // 2. Confirm `restart_kernel` clears `self.results`!
        session.results.insert(c1.id.clone(), c1.revision);
        session
            .request(Request::RestartKernel { python: None }, "cli")
            .unwrap();
        assert!(session.results.is_empty());
        assert!(session.snapshot().cells[0].previous_session);

        // 3. Confirm `finish_backend_switch` clears `self.results`!
        session.results.insert(c1.id.clone(), c1.revision);
        let _ = session.finish_backend_switch(
            crate::colab::KernelBackend::Local,
            Some((make_worker(), None)),
            "cli",
        );
        assert!(session.results.is_empty());
        assert!(session.snapshot().cells[0].previous_session);
    }

    #[test]
    fn retiring_worker_handles_both_active_and_expired_remote_capture_cleanups() {
        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("retiring_cleanups.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
        session.init_family().unwrap();

        let rt = "runtimes/retiring-cleanup-rt";
        let cp_active = "f1111111111111111111111111111111";
        let cp_expired = "f2222222222222222222222222222222";
        let sha_active = "1".repeat(64);
        let sha_expired = "2".repeat(64);

        session.record_unresolved_remote_capture_cleanup(UnresolvedRemoteCaptureCleanup {
            checkpoint_id: cp_active.into(),
            runtime_name: rt.into(),
            manifest_sha256: sha_active.clone(),
        });
        session.record_unresolved_remote_capture_cleanup(UnresolvedRemoteCaptureCleanup {
            checkpoint_id: cp_expired.into(),
            runtime_name: rt.into(),
            manifest_sha256: sha_expired.clone(),
        });

        // Worker moved to generation 2 while generation 1 is retiring!
        session.worker_generation = 2;
        session.retiring_workers.insert(
            1,
            RetiringWorkerState {
                process_exited: false,
                forwarder_closed: false,
            },
        );
        session.in_flight_remote_capture_cleanups.insert(
            "req-retiring-active".into(),
            InFlightRemoteCaptureCleanup {
                worker_generation: 1,
                checkpoint_id: cp_active.into(),
                runtime_name: crate::colab::normalize_runtime_name(rt),
                manifest_sha256: sha_active.clone(),
                deadline: Instant::now() + CHECKPOINT_TIMEOUT,
            },
        );
        session.expired_remote_capture_cleanups.insert(
            "req-retiring-expired".into(),
            InFlightRemoteCaptureCleanup {
                worker_generation: 1,
                checkpoint_id: cp_expired.into(),
                runtime_name: crate::colab::normalize_runtime_name(rt),
                manifest_sha256: sha_expired.clone(),
                deadline: Instant::now() - Duration::from_secs(1),
            },
        );

        // Deliver BOTH active AND expired cleanup confirmations from retiring generation 1!
        session.on_worker(
            1,
            WorkerEvent::Checkpoint {
                request_id: "req-retiring-active".into(),
                result: serde_json::json!({"checkpoint_id": cp_active}),
                error: None,
            },
        );
        session.on_worker(
            1,
            WorkerEvent::Checkpoint {
                request_id: "req-retiring-expired".into(),
                result: serde_json::json!({"checkpoint_id": cp_expired}),
                error: None,
            },
        );

        assert!(session.in_flight_remote_capture_cleanups.is_empty());
        assert!(session.expired_remote_capture_cleanups.is_empty());
        assert!(session.unresolved_remote_capture_cleanups.is_empty());
        assert!(session.is_remote_capture_cleanup_completed(cp_active, rt, &sha_active));
        assert!(session.is_remote_capture_cleanup_completed(cp_expired, rt, &sha_expired));
        assert!(
            session
                .branch
                .load_remote_capture_cleanups()
                .unwrap()
                .is_empty(),
            "both active and expired cleanup records from retiring worker must be removed from disk"
        );
    }

    #[test]
    fn disappeared_shared_cleanup_record_marked_complete_and_not_rewritten_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("shared_cleanup_complete.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
        session.init_family().unwrap();

        let rt = "runtimes/shared-cleanup-rt";
        let norm_rt = crate::colab::normalize_runtime_name(rt);
        let cp_id = "f3333333333333333333333333333333";
        let sha = "3".repeat(64);
        let entry = UnresolvedRemoteCaptureCleanup {
            checkpoint_id: cp_id.into(),
            runtime_name: norm_rt.clone(),
            manifest_sha256: sha.clone(),
        };

        // Record is initially on shared disk (loaded by this child session) with active + expired RPCs.
        session.record_unresolved_remote_capture_cleanup(entry.clone());
        assert!(session.loaded_remote_capture_cleanups.contains(cp_id));
        session.in_flight_remote_capture_cleanups.insert(
            "child-req-active".into(),
            InFlightRemoteCaptureCleanup {
                worker_generation: 1,
                checkpoint_id: cp_id.into(),
                runtime_name: norm_rt.clone(),
                manifest_sha256: sha.clone(),
                deadline: Instant::now() + CHECKPOINT_TIMEOUT,
            },
        );
        session.expired_remote_capture_cleanups.insert(
            "child-req-expired".into(),
            InFlightRemoteCaptureCleanup {
                worker_generation: 1,
                checkpoint_id: cp_id.into(),
                runtime_name: norm_rt.clone(),
                manifest_sha256: sha.clone(),
                deadline: Instant::now() - Duration::from_secs(1),
            },
        );

        // Peer session completes cleanup and deletes the shared record from disk!
        session
            .branch
            .remove_remote_capture_cleanup(cp_id, rt, &sha)
            .unwrap();
        assert!(
            session
                .branch
                .load_remote_capture_cleanups()
                .unwrap()
                .is_empty()
        );

        // Child reconciles against shared cleanup file -> MUST mark exact tuple completed locally
        // AND drop matching active/expired requests!
        session.reconcile_loaded_remote_capture_cleanups();
        assert!(session.is_remote_capture_cleanup_completed(cp_id, rt, &sha));
        assert!(session.in_flight_remote_capture_cleanups.is_empty());
        assert!(session.expired_remote_capture_cleanups.is_empty());
        assert!(
            !session
                .unresolved_remote_capture_cleanups
                .contains_key(cp_id)
        );

        // Even if a subsequent failure/retain/schedule arrives for that exact record, it MUST NEVER
        // be written back to shared disk!
        session.retain_unresolved_remote_capture_cleanup(entry.clone());
        session.finish_remote_capture_cleanup(
            InFlightRemoteCaptureCleanup {
                worker_generation: 1,
                checkpoint_id: cp_id.into(),
                runtime_name: norm_rt,
                manifest_sha256: sha.clone(),
                deadline: Instant::now() - Duration::from_secs(1),
            },
            1,
            Value::Null,
            Some("timeout".into()),
        );
        session.persist_unresolved_remote_capture_cleanups();
        assert!(
            session
                .branch
                .load_remote_capture_cleanups()
                .unwrap()
                .is_empty(),
            "disappeared shared cleanup record must NEVER be rewritten back to disk"
        );
    }

    #[test]
    fn stale_drive_push_and_failed_pull_advance_stream_sequence_so_subscribers_receive_new_link() {
        let dir = tempfile::tempdir().unwrap();
        let nb_path = storage::absolute(&dir.path().join("stream_relink.ipynb")).unwrap();
        let mut nb = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        let sha = storage::write_notebook(&nb_path, &mut nb).unwrap();

        let write_link = |file_id: &str, name: &str| {
            crate::drive::save_manifest(
                &nb_path,
                &crate::drive::DriveSyncManifest {
                    file_id: file_id.into(),
                    name: name.into(),
                    web_view_link: None,
                    head_revision_id: Some("rev-1".into()),
                    remote_modified_time: None,
                    last_synced_at: None,
                    last_synced_sha256: Some(sha.clone()),
                    conflict: false,
                    conflict_message: None,
                },
            )
            .unwrap();
        };
        write_link("1StreamLinkA0001", "a.ipynb");

        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);
        let seq_a = session.sequence;

        // 1. Relink A -> B externally, then deliver stale DrivePush failure -> MUST advance stream
        //    sequence AND invalidate replay so subscriber caught up at `seq_a` receives Projection with B!
        write_link("1StreamLinkB0002", "b.ipynb");
        let (push_tx, push_rx) = mpsc::sync_channel(1);
        session.drive_sync_in_flight = true;
        session.on_async(AsyncResult::DrivePush {
            actor: "desktop".into(),
            path: nb_path.clone(),
            result: Err(anyhow::anyhow!("stale link A conflict")),
            respond: push_tx,
        });
        assert!(matches!(push_rx.recv().unwrap(), Reply::Error { .. }));
        assert!(
            session.sequence > seq_a,
            "stale DrivePush refreshing changed link must advance stream sequence"
        );
        match session.read_stream(seq_a) {
            stream::Batch::Projection(proj) => {
                assert_eq!(
                    proj.state.drive.as_ref().map(|d| d.file_id.as_str()),
                    Some("1StreamLinkB0002")
                );
                assert!(!proj.state.drive_sync_in_flight);
            }
            _ => panic!(
                "subscriber at prior sequence must receive Projection with updated Drive link B"
            ),
        }

        // 2. Relink B -> C externally, then deliver failed DrivePull -> MUST advance stream sequence
        //    AND invalidate replay so subscriber caught up at `seq_b` receives Projection with C!
        let seq_b = session.sequence;
        write_link("1StreamLinkC0003", "c.ipynb");
        let (pull_tx, pull_rx) = mpsc::sync_channel(1);
        session.drive_sync_in_flight = true;
        session.on_async(AsyncResult::DrivePull {
            actor: "desktop".into(),
            path: nb_path,
            discard_local: true,
            expected_revision: session.revision,
            expected_file_hash: session.file_hash.clone(),
            expected_draft_generation: session.draft_generation,
            result: Err(anyhow::anyhow!("pull failed after relink")),
            respond: pull_tx,
        });
        assert!(matches!(pull_rx.recv().unwrap(), Reply::Error { .. }));
        assert!(
            session.sequence > seq_b,
            "failed DrivePull refreshing changed link must advance stream sequence"
        );
        match session.read_stream(seq_b) {
            stream::Batch::Projection(proj) => {
                assert_eq!(
                    proj.state.drive.as_ref().map(|d| d.file_id.as_str()),
                    Some("1StreamLinkC0003")
                );
                assert!(!proj.state.drive_sync_in_flight);
            }
            _ => panic!(
                "subscriber at prior sequence must receive Projection with updated Drive link C"
            ),
        }
    }

    #[test]
    fn session_state_drive_sync_in_flight_run_kernel_generation_and_worker_timeout_ms() {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);
        let Reply::Cell(cell) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "x = 1".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!("expected cell");
        };

        // 1. `SessionState.drive_sync_in_flight` and `Snapshot.drive_sync_in_flight` mirror live flag!
        assert!(!session.state().drive_sync_in_flight);
        assert!(!session.snapshot().drive_sync_in_flight);
        session.drive_sync_in_flight = true;
        assert!(session.state().drive_sync_in_flight);
        assert!(session.snapshot().drive_sync_in_flight);
        session.drive_sync_in_flight = false;

        // 2. Backwards-compatible deserialization when new fields are omitted!
        let mut state_val = serde_json::to_value(session.state()).unwrap();
        state_val
            .as_object_mut()
            .unwrap()
            .remove("drive_sync_in_flight");
        let decoded_state: SessionState = serde_json::from_value(state_val).unwrap();
        assert!(!decoded_state.drive_sync_in_flight);

        let mut snap_val = serde_json::to_value(session.snapshot()).unwrap();
        snap_val
            .as_object_mut()
            .unwrap()
            .remove("drive_sync_in_flight");
        let decoded_snap: Snapshot = serde_json::from_value(snap_val).unwrap();
        assert!(!decoded_snap.drive_sync_in_flight);

        // 3. `RunState.kernel_generation` records kernel generation at run start and preserves it
        //    across kernel restarts!
        let rpc_log = dir.path().join("rpc_timeout_ms.jsonl");
        let make_logging_worker = |log_file: &Path| {
            let script = format!(
                r#"
import json, os, socket, sys
log_path = {log:?}
def send(sock, obj):
    sock.sendall((json.dumps(obj) + "\n").encode("utf-8"))
with socket.socket(fileno=int(sys.argv[1])) as sock:
    send(sock, {{"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0"}})
    with sock.makefile("rb") as ch:
        while line := ch.readline():
            msg = json.loads(line)
            cmd = msg.get("command")
            with open(log_path, "a", encoding="utf-8") as f:
                f.write(json.dumps({{"command": cmd, "timeout_ms": msg.get("timeout_ms")}}) + "\n")
            if cmd == "execute":
                send(sock, {{"event": "finished", "run": msg["run"], "outcome": "succeeded"}})
            elif cmd == "inspect_vars":
                send(sock, {{"event": "variables", "request_id": msg["request_id"], "variables": []}})
            elif cmd == "complete":
                send(sock, {{"event": "completions", "request_id": msg["request_id"], "items": []}})
            elif cmd == "introspect_schema":
                send(sock, {{"event": "schema", "request_id": msg["request_id"], "tables": []}})
"#,
                log = log_file.to_string_lossy()
            );
            let (wtx, wrx) = mpsc::channel();
            (
                Worker::start_with_script(&real_py, dir.path(), &script, wtx).unwrap(),
                wrx,
            )
        };

        let (w0, rx0) = make_logging_worker(&rpc_log);
        session.worker_generation = 1;
        session.install_worker(w0);
        let run0 = session.enqueue(
            Some(cell.id.clone()),
            Some(cell.revision),
            "x = 1".into(),
            "cli",
        );
        // Queued (not yet started) run has `kernel_generation: None`.
        assert_eq!(
            session.run_state(&session.runs[&run0.id]).kernel_generation,
            None
        );
        session.advance();
        assert_eq!(
            session.run_state(&session.runs[&run0.id]).kernel_generation,
            Some(0)
        );
        let ev = rx0.recv_timeout(Duration::from_secs(5)).unwrap();
        session.on_worker(1, ev);

        // 4. Verify `inspect_vars` (8000ms), `complete` (8000ms), `introspect_schema` (10000ms),
        //    and tightened caller deadline propagate exact remaining `"timeout_ms"` to Python!
        let _ = session
            .try_defer_worker_rpc(&Request::Variables, "cli", None)
            .unwrap()
            .unwrap();
        assert!(matches!(
            rx0.recv_timeout(Duration::from_secs(5)).unwrap(),
            WorkerEvent::Variables { .. }
        ));
        let _ = session
            .try_defer_worker_rpc(
                &Request::Complete {
                    cell: cell.id.clone(),
                    line: 0,
                    col: 1,
                    source: None,
                },
                "cli",
                None,
            )
            .unwrap()
            .unwrap();
        assert!(matches!(
            rx0.recv_timeout(Duration::from_secs(5)).unwrap(),
            WorkerEvent::Completions { .. }
        ));
        let _ = session
            .try_defer_worker_rpc(
                &Request::IntrospectSchema {
                    connection: "local".into(),
                    refresh: true,
                },
                "cli",
                None,
            )
            .unwrap()
            .unwrap();
        assert!(matches!(
            rx0.recv_timeout(Duration::from_secs(5)).unwrap(),
            WorkerEvent::Schema { .. }
        ));
        let _ = session
            .try_defer_worker_rpc(
                &Request::IntrospectSchema {
                    connection: "local".into(),
                    refresh: true,
                },
                "cli",
                Some(Instant::now() + Duration::from_millis(2500)),
            )
            .unwrap()
            .unwrap();
        assert!(matches!(
            rx0.recv_timeout(Duration::from_secs(5)).unwrap(),
            WorkerEvent::Schema { .. }
        ));

        let logged: Vec<Value> = fs::read_to_string(&rpc_log)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let vars_entry = logged
            .iter()
            .find(|e| e["command"] == "inspect_vars")
            .unwrap();
        assert_eq!(vars_entry["timeout_ms"], 8000);
        let comp_entry = logged.iter().find(|e| e["command"] == "complete").unwrap();
        assert_eq!(comp_entry["timeout_ms"], 8000);
        let schema_entries: Vec<&Value> = logged
            .iter()
            .filter(|e| e["command"] == "introspect_schema")
            .collect();
        assert_eq!(schema_entries.len(), 2);
        assert_eq!(schema_entries[0]["timeout_ms"], 10000);
        let bounded_ms = schema_entries[1]["timeout_ms"].as_u64().unwrap();
        assert!(
            (1..=2500).contains(&bounded_ms),
            "expected remaining timeout_ms <= 2500, got {bounded_ms}"
        );

        // Restart kernel (kernel_generation 0 -> 1) and run again -> old run keeps Some(0), new run has Some(1)!
        session
            .request(Request::RestartKernel { python: None }, "cli")
            .unwrap();
        let (w1, rx1) = make_logging_worker(&dir.path().join("rpc_gen1.jsonl"));
        let gen1 = session.worker_generation;
        session.install_worker(w1);
        let run1 = session.enqueue(
            Some(cell.id.clone()),
            Some(cell.revision),
            "x = 1".into(),
            "cli",
        );
        session.advance();
        assert_eq!(
            session.run_state(&session.runs[&run0.id]).kernel_generation,
            Some(0),
            "pre-restart RunState must retain original kernel_generation=0"
        );
        assert_eq!(
            session.run_state(&session.runs[&run1.id]).kernel_generation,
            Some(1),
            "post-restart RunState must record kernel_generation=1"
        );
        let ev1 = rx1.recv_timeout(Duration::from_secs(5)).unwrap();
        session.on_worker(gen1, ev1);
        let mut run_val = serde_json::to_value(session.run_state(&session.runs[&run1.id])).unwrap();
        assert_eq!(run_val["kernel_generation"], 1);
        run_val.as_object_mut().unwrap().remove("kernel_generation");
        let decoded_run: RunState = serde_json::from_value(run_val).unwrap();
        assert_eq!(decoded_run.kernel_generation, None);
    }

    #[test]
    fn checkpoint_reconnect_bounds_remote_capture_cleanups_lock_by_op_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let nb_path = dir.path().join("reconnect_cleanup_lock.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
        session.init_family().unwrap();

        let rt = "runtimes/reconnect-lock-rt";
        let cp_cleanup = "c9111111111111111111111111111111";
        let cp_dl = "c9222222222222222222222222222222";
        let manifest_sha = "e".repeat(64);
        session.backend = crate::colab::KernelBackend::Colab {
            runtime_name: rt.into(),
            variant: "GPU".into(),
            accelerator: "T4".into(),
            shape: String::new(),
            label: "Colab · T4".into(),
            kernel_id: None,
        };
        // Persist a shared remote capture cleanup record and load it into session memory.
        let cleanup_entry = UnresolvedRemoteCaptureCleanup {
            checkpoint_id: cp_cleanup.into(),
            runtime_name: rt.into(),
            manifest_sha256: manifest_sha.clone(),
        };
        session
            .branch
            .upsert_remote_capture_cleanups(std::slice::from_ref(&cleanup_entry))
            .unwrap();
        session
            .unresolved_remote_capture_cleanups
            .insert(cp_cleanup.into(), cleanup_entry);
        session
            .loaded_remote_capture_cleanups
            .insert(cp_cleanup.into());

        // Hold `remote_capture_cleanups.lock` externally while checkpoint reconnect installs worker.
        let lock_path = session
            .branch
            .dir_for_test()
            .join("remote_capture_cleanups.lock");
        let held_lock = storage::lock(&lock_path).unwrap();

        let silent_worker_script = r#"
import json, os, socket, sys
with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}) + "\n").encode("utf-8"))
    with sock.makefile("rb") as ch:
        while ch.readline():
            pass
"#;
        let (wtx, wrx) = mpsc::channel();
        let worker =
            Worker::start_with_script(&real_py, dir.path(), silent_worker_script, wtx).unwrap();
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        let started = Instant::now();
        let deadline = started + Duration::from_millis(150);
        session.finish_checkpoint_worker_reconnect(
            branches::PendingReconnectCheckpoint::Download {
                checkpoint_id: cp_dl.into(),
                manifest: manifest_sha.clone(),
            },
            session.worker_generation,
            session.backend.clone(),
            deadline,
            branches::ReconnectWorkerOutcome::Ready {
                worker: Box::new(worker),
                rx: wrx,
                restored: false,
            },
            None,
            resp_tx,
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "checkpoint reconnect must NOT block unboundedly on remote_capture_cleanups.lock (took {elapsed:?})"
        );
        let Reply::Error { code, .. } = resp_rx.recv().unwrap() else {
            panic!("expected timeout error after deadline");
        };
        assert_eq!(code, "unavailable");
        // Cleanup record MUST remain retained for later retry (neither dispatched nor dropped)!
        assert!(
            session
                .unresolved_remote_capture_cleanups
                .contains_key(cp_cleanup),
            "unresolved remote capture cleanup must be retained when lock times out"
        );
        assert!(
            session.in_flight_remote_capture_cleanups.is_empty(),
            "must not dispatch unverified loaded cleanup before lock can be reconciled"
        );

        // Once lock is released, subsequent dispatch reconciles & dispatches cleanly!
        drop(held_lock);
        assert!(session.dispatch_remote_capture_cleanup(cp_cleanup, rt, &manifest_sha));
        assert_eq!(session.in_flight_remote_capture_cleanups.len(), 1);
    }

    #[test]
    fn unsent_pre_transmit_delete_rolls_back_via_op_id_allowing_pin_while_preserving_earlier_unresolved()
     {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let nb_path = dir.path().join("unsent_delete_rollback.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
        session.init_family().unwrap();
        let rt = "runtimes/unsent-del-rt";
        session.backend = crate::colab::KernelBackend::Colab {
            runtime_name: rt.into(),
            variant: "GPU".into(),
            accelerator: "T4".into(),
            shape: String::new(),
            label: "Colab · T4".into(),
            kernel_id: None,
        };

        let cp_fresh = "d2111111111111111111111111111111";
        let cp_prior_unresolved = "d2222222222222222222222222222222";
        let family_dir = session.branch.dir_for_test().to_path_buf();
        let mut frozen = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        let hash1 =
            storage::write_notebook(&family_dir.join(format!("{cp_fresh}.tb")), &mut frozen)
                .unwrap();
        let hash2 = storage::write_notebook(
            &family_dir.join(format!("{cp_prior_unresolved}.tb")),
            &mut frozen,
        )
        .unwrap();

        let family_path = family_dir.join("family.json");
        let mut fam: Value =
            serde_json::from_str(&fs::read_to_string(&family_path).unwrap()).unwrap();
        let branch_id = fam["nodes"][0]["info"]["id"].as_str().unwrap().to_owned();
        fam["points"] = serde_json::json!([
            {
                "info": {
                    "id": cp_fresh,
                    "branch": branch_id,
                    "cell": session.notebook.cells[0].id,
                    "run": "run-1",
                    "created_ms": 1,
                    "names": ["x"],
                    "size_bytes": 10,
                    "pinned": false,
                    "available": true,
                    "location": "Colab · T4",
                    "downloaded": false,
                    "colab": true
                },
                "manifest": "a".repeat(64),
                "context_hash": hash1,
                "parent_hash": "b".repeat(64),
                "backend": session.backend,
                "python": real_py
            },
            {
                "info": {
                    "id": cp_prior_unresolved,
                    "branch": branch_id,
                    "cell": session.notebook.cells[0].id,
                    "run": "run-1",
                    "created_ms": 2,
                    "names": ["x"],
                    "size_bytes": 10,
                    "pinned": false,
                    "available": true,
                    "location": "Colab · T4",
                    "downloaded": false,
                    "colab": true
                },
                "manifest": "c".repeat(64),
                "context_hash": hash2,
                "parent_hash": "b".repeat(64),
                "backend": session.backend,
                "python": real_py,
                "pending_op": {
                    "kind": "deleting",
                    "session": session.config.id,
                    "unresolved": true,
                    "op_id": "earlier-unresolved-op-1"
                }
            }
        ]);
        fs::write(&family_path, serde_json::to_vec_pretty(&fam).unwrap()).unwrap();

        // Start delete on `cp_fresh` while disconnected -> prepares ReconnectColabWorker with fresh `op_id`.
        let op = session
            .start_deferred_branch_op(
                &crate::branches::BranchRequest::DeleteCheckpoint {
                    checkpoint: cp_fresh.into(),
                },
                "cli",
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap()
            .expect("expected ReconnectWorker");
        let branches::DeferredBranchOp::ReconnectWorker(reconnect) = op else {
            panic!("expected ReconnectWorker");
        };
        let branches::PendingReconnectCheckpoint::Delete {
            op_id: Some(ref captured_op_id),
            ..
        } = reconnect.action
        else {
            panic!("expected Delete reconnect with op_id");
        };
        let op_id_str = captured_op_id.clone();

        // Simulate `persist_unresolved_delete_before_transmit` succeeded (writing `unresolved: true`
        // + matching `op_id` to `family.json`), then `family.lock` is held past `deadline` BEFORE
        // transmission when reconnect finishes!
        let mut fam_disk: Value =
            serde_json::from_str(&fs::read_to_string(&family_path).unwrap()).unwrap();
        fam_disk["points"][0]["pending_op"] = serde_json::json!({
            "kind": "deleting",
            "session": session.config.id,
            "unresolved": true,
            "op_id": op_id_str,
        });
        fs::write(&family_path, serde_json::to_vec_pretty(&fam_disk).unwrap()).unwrap();
        session.branch.mark_unresolved_delete(cp_fresh);

        let silent_worker_script = r#"
import json, os, socket, sys
with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}) + "\n").encode("utf-8"))
    with sock.makefile("rb") as ch:
        while ch.readline():
            pass
"#;
        let (wtx, wrx) = mpsc::channel();
        let worker =
            Worker::start_with_script(&real_py, dir.path(), silent_worker_script, wtx).unwrap();

        // Hold `family.lock` past the short deadline so pre-transmit rollback cannot acquire lock!
        let family_lock = storage::lock(&family_dir.join("family.lock")).unwrap();
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        session.finish_checkpoint_worker_reconnect(
            reconnect.action,
            reconnect.expected_generation,
            reconnect.backend,
            Instant::now() + Duration::from_millis(80),
            branches::ReconnectWorkerOutcome::Ready {
                worker: Box::new(worker),
                rx: wrx,
                restored: false,
            },
            None,
            resp_tx,
        );
        let Reply::Error { code, .. } = resp_rx.recv().unwrap() else {
            panic!("expected timeout error before transmit");
        };
        assert_eq!(code, "unavailable");

        // Release `family.lock` -> `PinCheckpoint` reconciles `deferred_unsent_delete_clears`
        // under `family.lock`, clears `cp_fresh`'s unsent marker (matching `op_id`), and SUCCEEDS!
        drop(family_lock);
        let Reply::Branch(state) = session
            .request(
                Request::Branch {
                    action: crate::branches::BranchRequest::PinCheckpoint {
                        checkpoint: cp_fresh.into(),
                        pinned: true,
                    },
                },
                "cli",
            )
            .expect("pin on unsent rolled-back delete MUST succeed after reconciliation")
        else {
            panic!("expected Branch reply");
        };
        let pinned_cp = state
            .checkpoints
            .iter()
            .find(|c| c.id == cp_fresh)
            .expect("cp_fresh present");
        assert!(pinned_cp.pinned);
        assert!(pinned_cp.available);

        // Meanwhile, an earlier unresolved marker with a DIFFERENT `op_id` MUST remain blocked
        // even if a non-matching `(checkpoint_id, wrong_op_id)` is present in rollback list!
        session
            .branch
            .reconcile_unresolved_deletes(&session.config.root, &session.config.id, None)
            .unwrap();
        let err_prior = session
            .request(
                Request::Branch {
                    action: crate::branches::BranchRequest::PinCheckpoint {
                        checkpoint: cp_prior_unresolved.into(),
                        pinned: true,
                    },
                },
                "cli",
            )
            .unwrap_err();
        assert_eq!(err_prior.code, "conflict");
        assert!(
            err_prior.message.contains("being deleted"),
            "{}",
            err_prior.message
        );

        // Also verify `deferred_unsent_delete_clears` directly with a non-matching `op_id`
        // preserves `cp_prior_unresolved`'s earlier unresolved marker!
        let fam_prior: Value =
            serde_json::from_str(&fs::read_to_string(&family_path).unwrap()).unwrap();
        assert_eq!(
            fam_prior["points"][1]["pending_op"]["op_id"].as_str(),
            Some("earlier-unresolved-op-1")
        );
        assert_eq!(fam_prior["points"][1]["pending_op"]["unresolved"], true);
    }

    #[test]
    fn canceled_reconnect_and_expired_download_cleanup_never_delete_other_sessions_completed_download()
     {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let nb_path = dir.path().join("two_session_dl.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();

        let (tx_a, rx_a) = mpsc::channel();
        let mut session_a = dummy_session_with(dir.path(), Some(nb_path.clone()), tx_a);
        session_a.init_family().unwrap();
        let rt = "runtimes/two-sess-dl-rt";
        let colab_backend = crate::colab::KernelBackend::Colab {
            runtime_name: rt.into(),
            variant: "GPU".into(),
            accelerator: "T4".into(),
            shape: String::new(),
            label: "Colab · T4".into(),
            kernel_id: None,
        };
        session_a.backend = colab_backend.clone();

        let cp_id = "e3111111111111111111111111111111";
        let family_dir = session_a.branch.dir_for_test().to_path_buf();
        let mut frozen = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        let context_hash =
            storage::write_notebook(&family_dir.join(format!("{cp_id}.tb")), &mut frozen).unwrap();
        let family_path = family_dir.join("family.json");
        let mut fam: Value =
            serde_json::from_str(&fs::read_to_string(&family_path).unwrap()).unwrap();
        let branch_id = fam["nodes"][0]["info"]["id"].as_str().unwrap().to_owned();
        fam["points"] = serde_json::json!([
            {
                "info": {
                    "id": cp_id,
                    "branch": branch_id,
                    "cell": session_a.notebook.cells[0].id,
                    "run": "run-1",
                    "created_ms": 1,
                    "names": ["x"],
                    "size_bytes": 10,
                    "pinned": false,
                    "available": true,
                    "location": "Colab · T4",
                    "downloaded": false,
                    "colab": true
                },
                "manifest": "d".repeat(64),
                "context_hash": context_hash,
                "parent_hash": "b".repeat(64),
                "backend": colab_backend,
                "python": real_py
            }
        ]);
        fs::write(&family_path, serde_json::to_vec_pretty(&fam).unwrap()).unwrap();

        // 1. Session A reserves download (needs reconnect — never dispatches download to worker).
        let op = session_a
            .start_deferred_branch_op(
                &crate::branches::BranchRequest::DownloadCheckpoint {
                    checkpoint: cp_id.into(),
                },
                "cli",
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap()
            .expect("expected ReconnectWorker");
        let branches::DeferredBranchOp::ReconnectWorker(reconnect) = op else {
            panic!("expected ReconnectWorker");
        };

        // 2. Session A enters shutdown (removing Session A's socket so Session B sees A is gone).
        session_a.stop = true;
        session_a.close_admission_and_stop_worker_for_shutdown();

        // 3. Session B opens the same family, acquires the download, writes checkpoint data,
        //    and commits `downloaded: true`!
        let (tx_b, _rx_b) = mpsc::channel();
        let mut session_b = dummy_session_with(dir.path(), Some(nb_path), tx_b);
        session_b.backend = colab_backend;
        let dl_dir = family_dir.join("data").join(cp_id);
        fs::create_dir_all(&dl_dir).unwrap();
        let payload_file = dl_dir.join("manifest.json");
        fs::write(&payload_file, b"{\"completed_by\":\"session_b\"}").unwrap();
        let mut fam_b: Value =
            serde_json::from_str(&fs::read_to_string(&family_path).unwrap()).unwrap();
        fam_b["points"][0]["info"]["downloaded"] = serde_json::json!(true);
        fam_b["points"][0]["pending_op"] = serde_json::Value::Null;
        fs::write(&family_path, serde_json::to_vec_pretty(&fam_b).unwrap()).unwrap();

        // 4. Session A's canceled reconnect finishes AND Session A completes `finish_shutdown`!
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        session_a.finish_checkpoint_worker_reconnect(
            reconnect.action,
            reconnect.expected_generation,
            reconnect.backend,
            Instant::now() + Duration::from_secs(5),
            branches::ReconnectWorkerOutcome::LaunchFailed(anyhow::anyhow!("session is closing")),
            None,
            resp_tx,
        );
        assert!(matches!(resp_rx.recv().unwrap(), Reply::Error { .. }));
        session_a.finish_shutdown(rx_a, Duration::from_millis(50));

        // Session B's completed download data AND `downloaded: true` MUST remain intact!
        assert!(
            payload_file.exists(),
            "canceled reconnect in Session A MUST NOT delete Session B's completed download!"
        );
        let fam_after: Value =
            serde_json::from_str(&fs::read_to_string(&family_path).unwrap()).unwrap();
        assert_eq!(fam_after["points"][0]["info"]["downloaded"], true);

        // 5. Part B: Dispatched download cleanup (`cleanup_expired_download_with_deadline`) holds
        //    `family.lock` continuously from check through directory removal — verify that while
        //    Session B holds `family.lock`, completes download, and releases lock, Session A's
        //    late cleanup observes `downloaded: true` under lock and preserves `payload_file`!
        let cp_id_2 = "e3222222222222222222222222222222";
        let dl_dir_2 = family_dir.join("data").join(cp_id_2);
        fs::create_dir_all(&dl_dir_2).unwrap();
        let payload_2 = dl_dir_2.join("manifest.json");
        fs::write(&payload_2, b"{\"completed_by\":\"session_b_locked\"}").unwrap();
        let mut fam_2: Value =
            serde_json::from_str(&fs::read_to_string(&family_path).unwrap()).unwrap();
        let mut pt2 = fam_2["points"][0].clone();
        pt2["info"]["id"] = serde_json::json!(cp_id_2);
        pt2["info"]["downloaded"] = serde_json::json!(false);
        fam_2["points"].as_array_mut().unwrap().push(pt2);
        fs::write(&family_path, serde_json::to_vec_pretty(&fam_2).unwrap()).unwrap();

        let lock_b = storage::lock(&family_dir.join("family.lock")).unwrap();
        let family_path_t = family_path.clone();
        let updater = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            let mut f: Value =
                serde_json::from_str(&fs::read_to_string(&family_path_t).unwrap()).unwrap();
            f["points"][1]["info"]["downloaded"] = serde_json::json!(true);
            fs::write(&family_path_t, serde_json::to_vec_pretty(&f).unwrap()).unwrap();
            drop(lock_b);
        });
        session_b.cleanup_expired_download_with_deadline(
            cp_id_2,
            Some(Instant::now() + Duration::from_secs(2)),
        );
        updater.join().unwrap();
        assert!(
            payload_2.exists(),
            "cleanup_expired_download_with_deadline must preserve download completed under family.lock"
        );
    }

    #[test]
    fn session_confirmed_destructive_drive_pull_refuses_external_disk_write_under_manifest_lock() {
        let dir = tempfile::tempdir().unwrap();
        let nb_path = storage::absolute(&dir.path().join("session_ext_write.ipynb")).unwrap();
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 'initial'".into())],
            ..Notebook::default()
        };
        let initial_sha = storage::write_notebook(&nb_path, &mut initial).unwrap();
        crate::drive::save_manifest(
            &nb_path,
            &crate::drive::DriveSyncManifest {
                file_id: "1TestFileId12345".into(),
                name: "session_ext_write.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-1".into()),
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: Some(initial_sha.clone()),
                conflict: false,
                conflict_message: None,
            },
        )
        .unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);
        session.file_hash = Some(initial_sha.clone());
        let remote_nb = Notebook {
            cells: vec![StoredCell::new("x = 'remote-v2'".into())],
            ..Notebook::default()
        };
        let staged = crate::drive::test_stage_drive_pull(&nb_path, &remote_nb, "rev-2").unwrap();

        // Hold manifest lock, modify disk file externally while `AsyncResult::DrivePull` with
        // `discard_local: true` is waiting for manifest lock, then release lock.
        let lock_path = crate::drive::manifest_lock_path_for(&nb_path).unwrap();
        let held_lock = storage::lock(&lock_path).unwrap();
        let nb_writer_path = nb_path.clone();
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            let mut external = Notebook {
                cells: vec![StoredCell::new("x = 'external-save'".into())],
                ..Notebook::default()
            };
            storage::write_notebook(&nb_writer_path, &mut external).unwrap();
            drop(held_lock);
        });

        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        session.drive_sync_in_flight = true;
        session.drive_sync_operation_id = Some("op-ext-race-1".into());
        session.on_async(AsyncResult::DrivePull {
            actor: "desktop".into(),
            path: nb_path.clone(),
            discard_local: true,
            expected_revision: session.revision,
            expected_file_hash: Some(initial_sha),
            expected_draft_generation: session.draft_generation,
            result: Ok(staged),
            respond: resp_tx,
        });
        writer.join().unwrap();

        let Reply::Error { cause, code, .. } = resp_rx.recv().unwrap() else {
            panic!("expected FileChanged refusal on external write under manifest lock");
        };
        assert_eq!(cause, Some(ErrorCause::FileChanged));
        assert_eq!(code, "changed");
        assert_eq!(
            session.last_drive_pull_outcome,
            Some(DrivePullCompletion {
                operation_id: "op-ext-race-1".into(),
                committed: false,
            })
        );
        let (on_disk, _) = storage::read_notebook(&nb_path).unwrap();
        assert_eq!(on_disk.cells[0].source, "x = 'external-save'");
    }

    #[test]
    fn drive_push_validates_expected_file_id_before_contacting_drive_for_force_and_normal() {
        let dir = tempfile::tempdir().unwrap();
        let nb_path = storage::absolute(&dir.path().join("force_push_expected_id.ipynb")).unwrap();
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        let sha = storage::write_notebook(&nb_path, &mut initial).unwrap();
        let write_link = |file_id: &str| {
            crate::drive::save_manifest(
                &nb_path,
                &crate::drive::DriveSyncManifest {
                    file_id: file_id.into(),
                    name: "nb.ipynb".into(),
                    web_view_link: None,
                    head_revision_id: Some("rev-1".into()),
                    remote_modified_time: None,
                    last_synced_at: None,
                    last_synced_sha256: Some(sha.clone()),
                    conflict: false,
                    conflict_message: None,
                },
            )
            .unwrap();
        };
        write_link("1FileOriginalPushA");

        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path.clone()), tx);
        // Point python at a nonexistent executable to prove Drive/Python is NEVER contacted!
        session.config.python = dir.path().join("nonexistent-python");
        assert_eq!(
            session.drive.as_ref().map(|d| d.file_id.as_str()),
            Some("1FileOriginalPushA")
        );

        // Relink notebook on disk from A -> B.
        write_link("1FileRelinkedPushB");
        let seq_before = session.sequence;

        // 1. Async forced push (`force: true`) with stale `expected_file_id` -> conflict refusal
        //    BEFORE contacting Drive, AND refreshes/publishes authoritative link B!
        let (tx_force, rx_force) = mpsc::sync_channel(1);
        assert!(
            session
                .try_defer_async_request(
                    &Request::DriveSync {
                        force: true,
                        pull: false,
                        discard_local: false,
                        expected_revision: None,
                        expected_draft_generation: None,
                        expected_file_id: Some("1FileOriginalPushA".into()),
                        operation_id: None,
                    },
                    "desktop",
                    tx_force,
                    None,
                )
                .is_none()
        );
        let Reply::Error { code, message, .. } = rx_force.recv().unwrap() else {
            panic!("expected conflict refusal on forced push with mismatched expected_file_id");
        };
        assert_eq!(code, "conflict");
        assert!(message.contains("1FileOriginalPushA"), "{message}");
        assert!(message.contains("1FileRelinkedPushB"), "{message}");
        assert!(!session.drive_sync_in_flight);
        assert_eq!(
            session.drive.as_ref().map(|d| d.file_id.as_str()),
            Some("1FileRelinkedPushB")
        );
        assert!(session.sequence > seq_before);
        match session.read_stream(seq_before) {
            stream::Batch::Projection(proj) => {
                assert_eq!(
                    proj.state.drive.as_ref().map(|d| d.file_id.as_str()),
                    Some("1FileRelinkedPushB")
                );
            }
            _ => panic!("expected replay invalidation Projection with link B"),
        }

        // 2. Async normal push (`force: false`) with stale `expected_file_id` -> also refused!
        let (tx_norm, rx_norm) = mpsc::sync_channel(1);
        assert!(
            session
                .try_defer_async_request(
                    &Request::DriveSync {
                        force: false,
                        pull: false,
                        discard_local: false,
                        expected_revision: None,
                        expected_draft_generation: None,
                        expected_file_id: Some("1FileOriginalPushA".into()),
                        operation_id: None,
                    },
                    "desktop",
                    tx_norm,
                    None,
                )
                .is_none()
        );
        assert!(matches!(
            rx_norm.recv().unwrap(),
            Reply::Error { code, .. } if code == "conflict"
        ));

        // 3. Sync `drive_sync` path (`force: true` & `force: false`) -> also refuses & refreshes!
        write_link("1FileRelinkedPushC");
        let sync_err = session
            .request(
                Request::DriveSync {
                    force: true,
                    pull: false,
                    discard_local: false,
                    expected_revision: None,
                    expected_draft_generation: None,
                    expected_file_id: Some("1FileRelinkedPushB".into()),
                    operation_id: None,
                },
                "cli",
            )
            .unwrap_err();
        assert_eq!(sync_err.code, "conflict");
        assert_eq!(
            session.drive.as_ref().map(|d| d.file_id.as_str()),
            Some("1FileRelinkedPushC")
        );
    }

    #[test]
    fn structural_undo_and_redo_after_idle_worker_disconnect_mark_restored_results_previous_session()
     {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx);

        let silent_worker_script = r#"
import json, os, socket, sys
with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}) + "\n").encode("utf-8"))
    with sock.makefile("rb") as ch:
        while ch.readline():
            pass
"#;
        let (wtx, _wrx) = mpsc::channel();
        let worker =
            Worker::start_with_script(&real_py, dir.path(), silent_worker_script, wtx).unwrap();
        session.worker_generation = 1;
        session.install_worker(worker);

        // 1. Add cell A (checkbox widget output) and simulate a succeeded current-kernel run.
        let Reply::Cell(cell_a) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "tb.checkbox('flag')".into(),
                    index: None,
                    run: None,
                },
                "ed-1",
            )
            .unwrap()
        else {
            panic!("expected Cell");
        };
        let checkbox_output = Output {
            kind: "display_data".into(),
            name: None,
            text: None,
            data: BTreeMap::from([(
                "application/vnd.turbobook.widget+json".into(),
                r#"{"id":"w-chk-1","kind":"checkbox","value":false}"#.into(),
            )]),
            ename: None,
            evalue: None,
            traceback: Vec::new(),
        };
        session.notebook.cells[0]
            .outputs
            .push(checkbox_output.clone());
        session.notebook.cells[0].set_result_revision(cell_a.revision);
        session.results.insert(cell_a.id.clone(), cell_a.revision);
        assert!(
            !session
                .cell_state(&session.notebook.cells[0])
                .previous_session,
            "result in live kernel must start with previous_session == false"
        );

        // 2. Delete cell A (records kernel_generation = 0 in undo snapshot).
        session
            .request(
                Request::Delete {
                    cell: cell_a.id.clone(),
                    revision: cell_a.revision,
                },
                "ed-1",
            )
            .unwrap();
        assert!(session.notebook.cells.is_empty());

        // 3. Disconnect idle worker: `kernel_generation` increments 0 -> 1 while `worker_generation`
        //    stays 1 (no replacement worker launched yet)!
        let gen_before_disconnect = session.worker_generation;
        session.on_worker(
            gen_before_disconnect,
            WorkerEvent::Disconnected("idle worker exited".into()),
        );
        assert_eq!(session.worker_generation, gen_before_disconnect);
        assert_eq!(session.kernel_generation, 1);
        assert!(session.results.is_empty());

        // 4. Undo delete -> cell A returns with historical output & result_revision retained,
        //    while `self.results` stays cleared so `previous_session == true`!
        let Reply::Snapshot(snap_undo) = session.request(Request::UndoStructure, "ed-1").unwrap()
        else {
            panic!("expected Snapshot from UndoStructure");
        };
        assert_eq!(snap_undo.cells.len(), 1);
        let restored = &snap_undo.cells[0];
        assert_eq!(restored.id, cell_a.id);
        assert_eq!(restored.outputs, vec![checkbox_output.clone()]);
        assert_eq!(restored.result_revision, Some(restored.revision));
        assert!(
            restored.previous_session,
            "undo after idle worker disconnect MUST mark restored results as previous_session == true"
        );
        assert!(
            !session.results.contains_key(&cell_a.id),
            "self.results must not re-associate disconnected kernel result as current"
        );
        assert!(
            session
                .cell_state(&session.notebook.cells[0])
                .previous_session
        );

        // 5. Also verify Redo direction across a worker disconnect:
        //    Start a fresh live worker, record a live result on cell A, add cell B, undo adding B
        //    (pushing snapshot with live result for A onto redo_stack), disconnect worker, then Redo!
        let (wtx2, _wrx2) = mpsc::channel();
        let worker2 =
            Worker::start_with_script(&real_py, dir.path(), silent_worker_script, wtx2).unwrap();
        session.worker_generation += 1;
        session.install_worker(worker2);
        let rev_a = session.revisions[&cell_a.id];
        session.results.insert(cell_a.id.clone(), rev_a);
        assert!(
            !session
                .cell_state(&session.notebook.cells[0])
                .previous_session
        );

        let _ = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "y = 2".into(),
                    index: None,
                    run: None,
                },
                "ed-1",
            )
            .unwrap();
        let _ = session.request(Request::UndoStructure, "ed-1").unwrap();
        let gen2 = session.worker_generation;
        session.on_worker(
            gen2,
            WorkerEvent::Disconnected("idle worker exited again".into()),
        );
        assert_eq!(session.worker_generation, gen2);
        assert_eq!(session.kernel_generation, 2);

        let Reply::Snapshot(snap_redo) = session.request(Request::RedoStructure, "ed-1").unwrap()
        else {
            panic!("expected Snapshot from RedoStructure");
        };
        assert_eq!(snap_redo.cells.len(), 2);
        assert!(
            snap_redo.cells[0].previous_session,
            "redo after idle worker disconnect MUST mark restored results as previous_session == true"
        );
        assert!(!session.results.contains_key(&cell_a.id));
    }

    #[test]
    fn finish_shutdown_joins_delayed_worker_forwarder_and_commits_late_deletion_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();
        let nb_path = dir.path().join("shutdown_delayed_forwarder.tb");
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut initial).unwrap();

        let (tx, rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx.clone());
        session.init_family().unwrap();
        let rt = "runtimes/shutdown-forwarder-rt";
        session.backend = crate::colab::KernelBackend::Colab {
            runtime_name: rt.into(),
            variant: "GPU".into(),
            accelerator: "T4".into(),
            shape: String::new(),
            label: "Colab · T4".into(),
            kernel_id: None,
        };

        let cp_del = "f4111111111111111111111111111111";
        let family_dir = session.branch.dir_for_test().to_path_buf();
        let mut frozen = Notebook {
            cells: vec![StoredCell::new("x = 1".into())],
            ..Notebook::default()
        };
        let context_hash =
            storage::write_notebook(&family_dir.join(format!("{cp_del}.tb")), &mut frozen).unwrap();
        let family_path = family_dir.join("family.json");
        let mut fam: Value =
            serde_json::from_str(&fs::read_to_string(&family_path).unwrap()).unwrap();
        let branch_id = fam["nodes"][0]["info"]["id"].as_str().unwrap().to_owned();
        fam["points"] = serde_json::json!([
            {
                "info": {
                    "id": cp_del,
                    "branch": branch_id,
                    "cell": session.notebook.cells[0].id,
                    "run": "run-1",
                    "created_ms": 1,
                    "names": ["x"],
                    "size_bytes": 10,
                    "pinned": false,
                    "available": true,
                    "location": "Colab · T4",
                    "downloaded": false,
                    "colab": true
                },
                "manifest": "f".repeat(64),
                "context_hash": context_hash,
                "parent_hash": "b".repeat(64),
                "backend": session.backend,
                "python": real_py,
                "pending_op": {
                    "kind": "deleting",
                    "session": session.config.id,
                    "unresolved": true
                }
            }
        ]);
        fs::write(&family_path, serde_json::to_vec_pretty(&fam).unwrap()).unwrap();

        let req_id = "req-delayed-forwarder-del".to_owned();
        session.worker_generation = 1;
        session.expired_checkpoints.insert(
            req_id.clone(),
            ExpiredCheckpointOp::Delete {
                checkpoint_id: cp_del.into(),
                worker_generation: 1,
                deadline: Instant::now() + Duration::from_secs(30),
            },
        );
        session.branch.mark_unresolved_delete(cp_del);

        // Spawn a delayed forwarder thread registered in `worker_forwarder_handles` that sleeps
        // LONGER than `finish_shutdown`'s `idle_timeout` (50ms) before delivering the confirmed
        // remote deletion receipt!
        session.active_worker_forwarders.insert(1);
        session.retiring_workers.insert(
            1,
            RetiringWorkerState {
                process_exited: true,
                forwarder_closed: false,
            },
        );
        let cmd_tx = tx.clone();
        let delayed_handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            let _ = cmd_tx.send(Message::Worker(
                1,
                WorkerEvent::Checkpoint {
                    request_id: req_id,
                    result: serde_json::json!({ "checkpoint_id": cp_del }),
                    error: None,
                },
            ));
            let _ = cmd_tx.send(Message::Async(Box::new(
                AsyncResult::WorkerForwarderClosed { generation: 1 },
            )));
        });
        session.worker_forwarder_handles.insert(1, delayed_handle);
        drop(tx);

        // Even with `idle_timeout = 40ms` (< 200ms forwarder delay), `finish_shutdown` MUST join
        // the forwarder thread, drain the late deletion receipt, and remove `cp_del` from catalog!
        session.finish_shutdown(rx, Duration::from_millis(40));

        let fam_after: Value =
            serde_json::from_str(&fs::read_to_string(&family_path).unwrap()).unwrap();
        assert!(
            fam_after["points"].as_array().unwrap().is_empty(),
            "delayed deletion receipt after idle_timeout MUST be joined, drained, and committed before shutdown finishes: {fam_after}"
        );
    }

    #[test]
    fn drive_sync_operation_id_emits_start_and_finish_events_and_records_exact_pull_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let path_a = storage::absolute(&dir.path().join("op_id_a.ipynb")).unwrap();
        let path_b = storage::absolute(&dir.path().join("op_id_b.ipynb")).unwrap();
        let mut initial = Notebook {
            cells: vec![StoredCell::new("x = 'v1'".into())],
            ..Notebook::default()
        };
        let sha_v1 = storage::write_notebook(&path_a, &mut initial).unwrap();
        crate::drive::save_manifest(
            &path_a,
            &crate::drive::DriveSyncManifest {
                file_id: "1TestFileId12345".into(),
                name: "op_id_a.ipynb".into(),
                web_view_link: None,
                head_revision_id: Some("rev-1".into()),
                remote_modified_time: None,
                last_synced_at: None,
                last_synced_sha256: Some(sha_v1.clone()),
                conflict: false,
                conflict_message: None,
            },
        )
        .unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(path_a.clone()), tx);
        session.file_hash = Some(sha_v1.clone());

        // 1. Committed pull records `last_drive_pull_outcome { op_id, committed: true }` in
        //    BOTH `SessionState` and `Snapshot` and emits start/finish events!
        let seq0 = session.sequence;
        session.drive_sync_in_flight = true;
        session.drive_sync_operation_id = Some("op-pull-ok".into());
        session.emit("drive_sync_started", None, Some("desktop"), None);
        assert!(session.sequence > seq0);
        let start_state = session.state();
        let start_snap = session.snapshot();
        assert!(start_state.drive_sync_in_flight);
        assert_eq!(
            start_state.drive_sync_operation_id.as_deref(),
            Some("op-pull-ok")
        );
        assert!(start_snap.drive_sync_in_flight);
        assert_eq!(
            start_snap.drive_sync_operation_id.as_deref(),
            Some("op-pull-ok")
        );

        let remote_v2 = Notebook {
            cells: vec![StoredCell::new("x = 'v2'".into())],
            ..Notebook::default()
        };
        let staged_v2 = crate::drive::test_stage_drive_pull(&path_a, &remote_v2, "rev-2").unwrap();
        let (tx1, rx1) = mpsc::sync_channel(1);
        session.on_async(AsyncResult::DrivePull {
            actor: "desktop".into(),
            path: path_a.clone(),
            discard_local: true,
            expected_revision: session.revision,
            expected_file_hash: session.file_hash.clone(),
            expected_draft_generation: session.draft_generation,
            result: Ok(staged_v2),
            respond: tx1,
        });
        assert!(matches!(rx1.recv().unwrap(), Reply::DriveSynced(_)));
        let after_ok_state = session.state();
        let after_ok_snap = session.snapshot();
        assert!(!after_ok_state.drive_sync_in_flight);
        assert_eq!(after_ok_state.drive_sync_operation_id, None);
        assert_eq!(
            after_ok_state.last_drive_pull_outcome,
            Some(DrivePullCompletion {
                operation_id: "op-pull-ok".into(),
                committed: true,
            })
        );
        assert_eq!(
            after_ok_snap.last_drive_pull_outcome,
            after_ok_state.last_drive_pull_outcome
        );

        // 2. Committed pull WITH post-commit error (`DriveSyncCommittedWithError`) ALSO records
        //    `committed: true`!
        let remote_v3 = Notebook {
            cells: vec![StoredCell::new("x = 'v3'".into())],
            ..Notebook::default()
        };
        let staged_v3 = crate::drive::test_stage_drive_pull(&path_a, &remote_v3, "rev-3").unwrap();
        storage::inject_post_persist_sync_fault(path_a.clone());
        let (tx2, rx2) = mpsc::sync_channel(1);
        session.drive_sync_in_flight = true;
        session.drive_sync_operation_id = Some("op-pull-warn".into());
        session.on_async(AsyncResult::DrivePull {
            actor: "desktop".into(),
            path: path_a.clone(),
            discard_local: true,
            expected_revision: session.revision,
            expected_file_hash: session.file_hash.clone(),
            expected_draft_generation: session.draft_generation,
            result: Ok(staged_v3),
            respond: tx2,
        });
        assert!(matches!(
            rx2.recv().unwrap(),
            Reply::DriveSyncCommittedWithError { .. }
        ));
        assert_eq!(
            session.state().last_drive_pull_outcome,
            Some(DrivePullCompletion {
                operation_id: "op-pull-warn".into(),
                committed: true,
            })
        );

        // 3. Pre-commit failure (including Save As changing path A -> B mid-pull!) records
        //    `committed: false` and ALWAYS emits finish state-change event for path B without
        //    attaching A's Drive metadata to B!
        session.drive_sync_in_flight = true;
        session.drive_sync_operation_id = Some("op-pull-save-as".into());
        session.emit("drive_sync_started", None, Some("desktop"), None);
        session
            .request(
                Request::Save {
                    revision: session.revision,
                    path: Some(path_b.clone()),
                    overwrite: false,
                    strip_outputs: false,
                },
                "desktop",
            )
            .unwrap();
        let seq_after_save = session.sequence;
        let (tx3, rx3) = mpsc::sync_channel(1);
        session.on_async(AsyncResult::DrivePull {
            actor: "desktop".into(),
            path: path_a,
            discard_local: true,
            expected_revision: session.revision,
            expected_file_hash: session.file_hash.clone(),
            expected_draft_generation: session.draft_generation,
            result: Err(anyhow::anyhow!("canceled")),
            respond: tx3,
        });
        assert!(matches!(rx3.recv().unwrap(), Reply::Error { .. }));
        assert!(session.sequence > seq_after_save);
        let after_fail = session.state();
        assert_eq!(after_fail.path.as_ref(), Some(&path_b));
        assert!(after_fail.drive.is_none());
        assert!(!after_fail.drive_sync_in_flight);
        assert_eq!(after_fail.drive_sync_operation_id, None);
        assert_eq!(
            after_fail.last_drive_pull_outcome,
            Some(DrivePullCompletion {
                operation_id: "op-pull-save-as".into(),
                committed: false,
            })
        );
    }

    #[test]
    fn connection_establishes_inspection_deadlines_and_aborts_cold_worker_before_dispatch() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let real_py = client::resolve_python(None, dir.path()).unwrap();

        // 1. Verify production `handle_connection` sets absolute `operation_deadline` on accept
        //    (~8s for Variables/Complete, ~10s for IntrospectSchema)!
        let check_prod_deadline = |req: Request, expected_secs: u64| {
            let (tx, rx) = mpsc::channel();
            let (client_sock, server_sock) = UnixStream::pair().unwrap();
            let conn = thread::spawn(move || handle_connection(server_sock, &tx));
            let mut client_writer = client_sock.try_clone().unwrap();
            let accepted_at = Instant::now();
            client::send(
                &mut client_writer,
                &Envelope {
                    version: 1,
                    actor: "cli".into(),
                    request: req,
                },
            )
            .unwrap();
            let Message::Request(_, respond, _, deadline) =
                rx.recv_timeout(Duration::from_secs(2)).unwrap()
            else {
                panic!("expected Message::Request");
            };
            let deadline =
                deadline.expect("production connection MUST establish operation_deadline");
            let budget = deadline.saturating_duration_since(accepted_at);
            assert!(
                budget >= Duration::from_secs(expected_secs - 1)
                    && budget <= Duration::from_secs(expected_secs + 1),
                "expected ~{expected_secs}s deadline, got {budget:?}"
            );
            let _ = respond.send(Reply::Ok);
            let mut reader = BufReader::new(client_sock);
            let _: Option<Reply> = client::receive(&mut reader).unwrap();
            conn.join().unwrap().unwrap();
        };
        check_prod_deadline(Request::Variables, 8);
        check_prod_deadline(
            Request::Complete {
                cell: "c1".into(),
                line: 0,
                col: 0,
                source: None,
            },
            8,
        );
        check_prod_deadline(
            Request::IntrospectSchema {
                connection: "local".into(),
                refresh: true,
            },
            10,
        );

        // 2. Connection-level regression test delaying cold worker startup past the caller's
        //    deadline -> MUST time out cleanly with 0 inspection commands dispatched!
        let cmd_log = dir.path().join("slow_startup_cmds.log");
        let slow_py = dir.path().join("slow_worker_python.sh");
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ] || [ \"$1\" = \"-V\" ]; then echo 'Python 3.11.0'; exit 0; fi\nif [ \"$1\" = \"-c\" ] && printf '%s' \"$2\" | grep -q 'sys.version_info'; then echo '3.11.0'; exit 0; fi\nfor arg in \"$@\"; do last=\"$arg\"; done\nsleep 0.45\nexec \"{}\" -c 'import json, os, socket, sys\nwith socket.socket(fileno=int(sys.argv[1])) as sock:\n    sock.sendall((json.dumps({{\"event\":\"ready\",\"version\":2,\"pid\":os.getpid(),\"python_version\":\"3.12.0\",\"rss_bytes\":1024}}) + \"\\n\").encode(\"utf-8\"))\n    with sock.makefile(\"rb\") as ch:\n        for line in ch:\n            with open(r\"{}\", \"ab\") as f:\n                f.write(line)\n' \"$last\"\n",
            real_py.display(),
            cmd_log.display()
        );
        fs::write(&slow_py, script).unwrap();
        fs::set_permissions(&slow_py, fs::Permissions::from_mode(0o700)).unwrap();

        let (tx, rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), None, tx.clone());
        session.config.explicit_python = Some(slow_py.clone());
        session.config.python = slow_py;
        session.python_verified = true;
        assert!(session.worker.is_none());

        let (client_sock, server_sock) = UnixStream::pair().unwrap();
        let conn_tx = tx.clone();
        let conn_thread = thread::spawn(move || {
            handle_connection_with_timeouts(
                server_sock,
                &conn_tx,
                ConnectionTimeoutOverrides {
                    schema: Some(Duration::from_millis(180)),
                    ..ConnectionTimeoutOverrides::default()
                },
            )
        });
        let mut client_writer = client_sock.try_clone().unwrap();
        client::send(
            &mut client_writer,
            &Envelope {
                version: 1,
                actor: "cli".into(),
                request: Request::IntrospectSchema {
                    connection: "local".into(),
                    refresh: true,
                },
            },
        )
        .unwrap();
        let Message::Request(env, respond, sent, deadline) =
            rx.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("expected IntrospectSchema request");
        };
        assert!(deadline.is_some());
        session.handle_request_message_with_deadline(env, respond, sent, deadline);

        let mut reader = BufReader::new(client_sock);
        let reply: Reply = client::receive(&mut reader).unwrap().unwrap();
        assert!(
            matches!(
                reply,
                Reply::Error {
                    ref code,
                    cause: Some(ErrorCause::Disconnected),
                    ..
                } if code == "unavailable"
            ),
            "expected unavailable timeout reply, got: {reply:?}"
        );
        conn_thread.join().unwrap().unwrap();
        let dispatched = fs::read_to_string(&cmd_log).unwrap_or_default();
        assert!(
            dispatched.trim().is_empty(),
            "0 inspection commands must be dispatched when cold worker startup exceeds caller deadline, saw: {dispatched}"
        );

        // 3. Also verify queue wait exceeding deadline for `Variables` and `Complete` on a LIVE
        //    worker dispatches 0 inspection commands!
        let live_cmd_log = dir.path().join("live_expired_cmds.log");
        let logging_script = format!(
            r#"
import json, os, socket, sys
with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({{"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}}) + "\n").encode("utf-8"))
    with sock.makefile("rb") as ch:
        for line in ch:
            with open(r"{}", "ab") as f:
                f.write(line)
"#,
            live_cmd_log.display()
        );
        let (wtx, _wrx) = mpsc::channel();
        let live_worker =
            Worker::start_with_script(&real_py, dir.path(), &logging_script, wtx).unwrap();
        session.install_worker(live_worker);
        let Reply::Cell(cell) = session
            .request(
                Request::Add {
                    kind: CellKind::Code,
                    source: "x = 1".into(),
                    index: None,
                    run: None,
                },
                "cli",
            )
            .unwrap()
        else {
            panic!("expected Cell");
        };
        for req in [
            Request::Variables,
            Request::Complete {
                cell: cell.id.clone(),
                line: 0,
                col: 1,
                source: None,
            },
        ] {
            let (c_sock, s_sock) = UnixStream::pair().unwrap();
            let c_tx = tx.clone();
            let handle = thread::spawn(move || {
                handle_connection_with_timeouts(
                    s_sock,
                    &c_tx,
                    ConnectionTimeoutOverrides {
                        inspect: Some(Duration::from_millis(40)),
                        ..ConnectionTimeoutOverrides::default()
                    },
                )
            });
            let mut cw = c_sock.try_clone().unwrap();
            client::send(
                &mut cw,
                &Envelope {
                    version: 1,
                    actor: "cli".into(),
                    request: req,
                },
            )
            .unwrap();
            let Message::Request(env, respond, sent, dl) =
                rx.recv_timeout(Duration::from_secs(2)).unwrap()
            else {
                panic!("expected inspection request");
            };
            // Simulate queue wait exceeding the connection's accepted deadline!
            thread::sleep(Duration::from_millis(60));
            session.handle_request_message_with_deadline(env, respond, sent, dl);
            let mut rd = BufReader::new(c_sock);
            let reply: Reply = client::receive(&mut rd).unwrap().unwrap();
            assert!(
                matches!(reply, Reply::Variables(ref v) if v.is_empty())
                    || matches!(reply, Reply::Completions(ref c) if c.is_empty()),
                "expired queued inspection must return empty immediately: {reply:?}"
            );
            handle.join().unwrap().unwrap();
        }
        let live_dispatched = fs::read_to_string(&live_cmd_log).unwrap_or_default();
        assert!(
            live_dispatched.trim().is_empty(),
            "0 inspection commands must be dispatched when queue wait exceeds deadline, saw: {live_dispatched}"
        );
    }

    #[test]
    fn reopened_cell_reserves_retained_result_revision_and_rejects_u64_max_collision() {
        let dir = tempfile::tempdir().unwrap();
        let nb_path = dir.path().join("reserved_result_rev.ipynb");

        let mut cell_max = StoredCell::new("x = 'near-max'".into());
        cell_max.id = "cell-max-res".into();
        cell_max.set_source_revision(u64::MAX - 1);
        cell_max.set_result_revision(u64::MAX);
        cell_max.outputs.push(Output {
            kind: "stream".into(),
            name: Some("stdout".into()),
            text: Some("old-output\n".into()),
            data: BTreeMap::new(),
            ename: None,
            evalue: None,
            traceback: Vec::new(),
        });

        let mut cell_skip = StoredCell::new("y = 'five'".into());
        cell_skip.id = "cell-skip-res".into();
        cell_skip.set_source_revision(5);
        cell_skip.set_result_revision(6);
        cell_skip.outputs.push(Output {
            kind: "stream".into(),
            name: Some("stdout".into()),
            text: Some("stale-six\n".into()),
            data: BTreeMap::new(),
            ename: None,
            evalue: None,
            traceback: Vec::new(),
        });

        let mut nb = Notebook {
            cells: vec![cell_max, cell_skip],
            ..Notebook::default()
        };
        storage::write_notebook(&nb_path, &mut nb).unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut session = dummy_session_with(dir.path(), Some(nb_path), tx);
        assert_eq!(session.revisions["cell-max-res"], u64::MAX - 1);
        assert_eq!(session.highest_cell_revisions["cell-max-res"], u64::MAX);
        assert_eq!(session.revisions["cell-skip-res"], 5);
        assert_eq!(session.highest_cell_revisions["cell-skip-res"], 6);

        // Editing the `u64::MAX - 1` cell whose retained `result_revision == Some(u64::MAX)`
        // MUST reject cleanly on `u64::MAX` exhaustion and NEVER advance source revision to u64::MAX!
        let err = session
            .request(
                Request::Edit {
                    cell: "cell-max-res".into(),
                    revision: u64::MAX - 1,
                    source: "x = 'edited'".into(),
                    run: None,
                },
                "ed-1",
            )
            .unwrap_err();
        assert_eq!(err.code, "conflict");
        assert!(err.message.contains("u64::MAX"), "{}", err.message);
        assert_eq!(session.revisions["cell-max-res"], u64::MAX - 1);

        // Editing cell with `source_revision = 5` and retained `result_revision = Some(6)`
        // MUST skip 6 and allocate revision 7 so stale result_revision != source_revision!
        let Reply::Cell(edited) = session
            .request(
                Request::Edit {
                    cell: "cell-skip-res".into(),
                    revision: 5,
                    source: "y = 'seven'".into(),
                    run: None,
                },
                "ed-1",
            )
            .unwrap()
        else {
            panic!("expected Cell reply");
        };
        assert_eq!(edited.revision, 7);
        assert_eq!(edited.result_revision, Some(6));
    }
}
