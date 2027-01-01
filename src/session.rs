use crate::{
    history::{self, History, JournalEdit, RequestKey},
    ipc::{self, Config},
    journal::{self, CellResult, Entry, Journal},
    process::is_timeout_error,
    protocol::*,
    python,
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
        atomic::{AtomicBool, Ordering},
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
mod remote_cleanup;
mod reviews;
mod runs;
mod stream;
mod worker_supervisor;
use remote_cleanup::{
    InFlightRemoteCaptureCleanup, RemoteCaptureCleanupTracker, UnresolvedRemoteCaptureCleanup,
};
use reviews::{AgentState, ReviewOutcomeStore};
use runs::{BoundedMap, BoundedSet, ExecutionQueue, RunRecord, SqlRunSpec};
use worker_supervisor::{
    DeferredWorkerRpc, ExclusiveOp, ExpiredCheckpointOp, PendingWorkerRpc, PreparedBackendSwitch,
    RetiringWorkerState, WorkerRpcKind, WorkerRpcRecipient, WorkerSupervisor,
};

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

struct StructureHistory {
    edits: History,
    unchanged_edits: BoundedMap<(String, Reply)>,
    undo_stack: VecDeque<StructureSnapshot>,
    redo_stack: VecDeque<StructureSnapshot>,
}

struct EditorPresence {
    editors: HashMap<String, ActorKind>,
    was_attached: bool,
    drafts: BTreeMap<String, Draft>,
    recovered_drafts: Vec<Draft>,
    draft_generation: u64,
}

struct RecoveryState {
    path: PathBuf,
    pending: Option<Recovery>,
    journal: Journal,
    checkpoint_required: bool,
    unknown_runs: Vec<String>,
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
        op_id: Option<String>,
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

fn validate_drive_sync_operation_id(
    operation_id: Option<&str>,
) -> std::result::Result<Option<String>, Fault> {
    let Some(id) = operation_id.filter(|id| !id.is_empty()) else {
        return Ok(None);
    };
    if id.len() > crate::protocol::MAX_DRIVE_SYNC_OPERATION_ID_BYTES
        || id.bytes().any(|b| b < 0x20 || b == 0x7f)
        || serde_json::to_string(id)
            .map(|encoded| encoded.len() > crate::protocol::MAX_DRIVE_SYNC_OPERATION_ID_BYTES + 2)
            .unwrap_or(true)
    {
        return Err(Fault::invalid(format!(
            "drive sync operation_id exceeds maximum length of {} bytes or contains invalid control characters",
            crate::protocol::MAX_DRIVE_SYNC_OPERATION_ID_BYTES
        )));
    }
    Ok(Some(id.to_owned()))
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
    notebook: Notebook,
    revisions: HashMap<String, u64>,
    highest_reserved_revisions: HashMap<String, u64>,
    results: HashMap<String, u64>,
    cell_output_generations: HashMap<String, u64>,
    loaded_output_generation: u64,
    revision: u64,
    saved: u64,
    execution_count: usize,
    file_hash: Option<String>,
    commands: Sender<Message>,
    runs: HashMap<String, RunRecord>,
    queue: ExecutionQueue,
    history: StructureHistory,
    presence: EditorPresence,
    recovery: RecoveryState,
    events: VecDeque<LegacyEvent>,
    replay: stream::Replay,
    output_cache: stream::OutputCache,
    sequence: u64,
    vars_generation: u64,
    drive: Option<crate::drive::DriveSyncMeta>,
    last_drive_pull_outcome: Option<DrivePullCompletion>,
    reopen_required: Option<String>,
    supervisor: WorkerSupervisor,
    remote_cleanups: RemoteCaptureCleanupTracker,
    exclusive_op: ExclusiveOp,
    guided: AgentState,
    review_outcomes: ReviewOutcomeStore,
    stop: bool,
    discard: bool,
}

pub fn serve_if_requested() -> Result<bool> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.first().is_none_or(|value| value != "__serve") {
        return Ok(false);
    }
    let id = args
        .get(1)
        .and_then(|id| id.to_str())
        .context("missing session ID")?;
    ipc::validate_id(id)?;
    let root = ipc::root()?;
    let config: Config = storage::read_optional(&ipc::config_path(&root, id))?
        .context("missing session configuration")?;
    use std::os::fd::FromRawFd;
    ensure!(
        unsafe { libc::fcntl(3, libc::F_SETFD, libc::FD_CLOEXEC) } >= 0,
        "missing inherited session socket"
    );
    let listener = unsafe { UnixListener::from_raw_fd(3) };
    drop(ipc::registry_lock(&root)?);
    let result = serve(config, listener);
    ipc::cleanup_session_files(&root, id)?;
    result?;
    Ok(true)
}

pub(crate) fn serve(config: Config, listener: UnixListener) -> Result<()> {
    let (sender, commands) = mpsc::channel();
    let incoming = sender.clone();
    thread::spawn(move || {
        for stream in listener.incoming().map_while(std::result::Result::ok) {
            let accepted_at = Instant::now();
            let incoming = incoming.clone();
            thread::spawn(move || {
                let _ = handle_connection_at(stream, &incoming, accepted_at);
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
    let registry = ipc::registry_lock(&session.config.root)?;
    if let Some(path) = &session.config.path {
        let binding = ipc::binding(&session.config.root, path);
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

fn handle_connection_at(
    stream: UnixStream,
    incoming: &Sender<Message>,
    accepted_at: Instant,
) -> Result<()> {
    handle_connection_with_timeouts_at(
        stream,
        incoming,
        ConnectionTimeoutOverrides::default(),
        accepted_at,
    )
}

fn handle_connection_with_timeouts_at(
    stream: UnixStream,
    incoming: &Sender<Message>,
    overrides: ConnectionTimeoutOverrides,
    accepted_at: Instant,
) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream);
    let Some(request): Option<Envelope> = ipc::receive(&mut reader)? else {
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
            (recv_timeout, Some(accepted_at + op_timeout))
        }
        Request::Complete { .. } => {
            let op_timeout = overrides.inspect.unwrap_or(WORKER_RPC_TIMEOUT);
            let recv_timeout = overrides
                .inspect
                .map(|d| d + Duration::from_secs(2))
                .unwrap_or(Duration::from_secs(20));
            (recv_timeout, Some(accepted_at + op_timeout))
        }
        Request::IntrospectSchema { .. } => {
            let op_timeout = overrides.schema.unwrap_or(SCHEMA_RPC_TIMEOUT);
            let recv_timeout = overrides
                .schema
                .map(|d| d + Duration::from_secs(2))
                .unwrap_or(Duration::from_secs(20));
            (recv_timeout, Some(accepted_at + op_timeout))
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
    let sent = ipc::send(reader.get_mut(), &reply);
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

#[derive(Clone, Copy, Eq, PartialEq)]
enum RpcFailMode {
    TimeoutOrDisconnect { timed_out: bool },
    NonblockingRetirement,
    Shutdown,
}

impl Session {
    fn load(config: Config, commands: Sender<Message>) -> Result<Self> {
        let (notebook, file_hash) = read_at(config.path.as_deref())?;
        let revisions: HashMap<String, u64> = notebook
            .cells
            .iter()
            .map(|cell| (cell.id.clone(), cell.source_revision()))
            .collect();
        let highest_reserved_revisions: HashMap<String, u64> = notebook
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
        let remote_cleanups = RemoteCaptureCleanupTracker::from_loaded(
            branch.load_remote_capture_cleanups().unwrap_or_default(),
        );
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
        let supervisor = WorkerSupervisor::new(branch.backend.clone());
        Ok(Self {
            config,
            analytics: None,
            notebook,
            revisions,
            highest_reserved_revisions,
            results: HashMap::new(),
            cell_output_generations: HashMap::new(),
            loaded_output_generation: 0,
            revision: 1,
            saved: 1,
            execution_count: 0,
            file_hash,
            commands,
            runs: HashMap::new(),
            queue: ExecutionQueue::new(MAX_REQUEST_KEYS),
            history: StructureHistory {
                edits: edits.into(),
                unchanged_edits: BoundedMap::new(MAX_REQUEST_KEYS),
                undo_stack: VecDeque::new(),
                redo_stack: VecDeque::new(),
            },
            presence: EditorPresence {
                editors: HashMap::new(),
                was_attached: false,
                drafts: BTreeMap::new(),
                recovered_drafts: vec![],
                draft_generation: 0,
            },
            recovery: RecoveryState {
                path: recovery_path,
                pending: recovery,
                journal: Journal::default(),
                checkpoint_required: false,
                unknown_runs,
            },
            events: VecDeque::new(),
            replay: stream::Replay::default(),
            output_cache: stream::OutputCache::default(),
            sequence: 0,
            vars_generation: 0,
            branch,
            drive,
            last_drive_pull_outcome: None,
            reopen_required: None,
            supervisor,
            remote_cleanups,
            exclusive_op: ExclusiveOp::Idle,
            guided: AgentState::default(),
            review_outcomes: ReviewOutcomeStore::default(),
            stop: false,
            discard: false,
        })
    }

    fn run(&mut self, commands: Receiver<Message>) {
        let attach_deadline = Instant::now() + Duration::from_secs(20);
        while !self.stop {
            let mut next_deadline = (self.config.lifetime == Lifetime::Editor
                && !self.presence.was_attached)
                .then_some(attach_deadline);
            if let Some(deadline) = self.supervisor.next_rpc_deadline() {
                next_deadline = Some(next_deadline.map_or(deadline, |d| d.min(deadline)));
            }
            if let Some(deadline) = self.remote_cleanups.next_deadline() {
                next_deadline = Some(next_deadline.map_or(deadline, |d| d.min(deadline)));
            }
            if self.branch.waiting || self.has_pending_deferred_local_work() {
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
                        && self.presence.editors.is_empty()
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
                        && !self.presence.was_attached
                        && Instant::now() >= attach_deadline
                    {
                        self.stop = true;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            if !self.stop {
                self.flush_deferred_local_work_nonblocking();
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
            let has_retiring = !self.supervisor.retiring_workers.is_empty();
            let has_bg = self.exclusive_op.has_running_task()
                || self.supervisor.has_running_background_tasks();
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
        // active worker, and fail pending RPCs in memory only (preserving dispatched deletion and
        // capture request IDs so queued receipts are drained below before taking catalog/queue locks).
        self.close_admission_and_stop_worker_for_shutdown();
        // Keep draining incoming worker/async messages while retiring workers exit and their
        // forwarders close so queued late checkpoint capture/deletion receipts and reconnect tasks
        // are processed before final reconciliation and persistence.
        self.drain_shutdown_messages(&commands, idle_timeout);
        self.join_background_tasks();
        // Once active and retiring workers have exited (closing every worker event sender), join
        // retained forwarding threads and drain remaining messages before final reconciliation so
        // delayed deletion receipts arriving after `idle_timeout` are not dropped.
        self.supervisor.join_all_forwarders();
        while let Ok(msg) = commands.try_recv() {
            self.handle_shutdown_message(msg);
        }
        self.join_background_tasks();
        while let Ok(msg) = commands.try_recv() {
            self.handle_shutdown_message(msg);
        }
        drop(commands);
        // Run blocking queue maintenance, catalog reconciliation, and cleanup persistence after
        // `Reply::Ok` has been sent and all background/worker tasks have exited.
        if let Err(error) = self.branch.cleanup_queue_for_shutdown(&self.config) {
            self.branch.report(error);
        }
        self.supervisor.retiring_workers.clear();
        self.reconcile_expired_checkpoints(None);
        self.persist_unresolved_remote_capture_cleanups();
        let _ = self.branch.reconcile_deferred_ops(&self.config.id, None);
    }

    pub(in crate::session) fn retire_uninstalled_worker(&mut self, worker: Worker) {
        self.spawn_tracked_background_task(move || {
            drop(worker);
        });
    }

    fn spawn_tracked_background_task(&mut self, task: impl FnOnce() + Send + 'static) {
        self.supervisor.spawn_background_task(task);
    }

    fn join_background_tasks(&mut self) {
        if let Some(handle) = self.exclusive_op.take_task_for_join() {
            let _ = handle.join();
        }
        self.supervisor.join_background_tasks();
    }

    fn record_highest_revision(&mut self, id: &str, rev: u64) {
        let entry = self
            .highest_reserved_revisions
            .entry(id.to_owned())
            .or_insert(rev);
        if rev > *entry {
            *entry = rev;
        }
    }

    fn record_all_current_revisions(&mut self) {
        for (id, &rev) in &self.revisions {
            let entry = self
                .highest_reserved_revisions
                .entry(id.clone())
                .or_insert(rev);
            if rev > *entry {
                *entry = rev;
            }
        }
        for cell in &self.notebook.cells {
            if let Some(res_rev) = cell.result_revision() {
                let entry = self
                    .highest_reserved_revisions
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
            .highest_reserved_revisions
            .get(id)
            .copied()
            .unwrap_or(0)
            .max(current)
            .max(retained_result);
        floor
            .checked_add(1)
            .ok_or_else(|| Fault::conflict(format!("cell '{id}' revision reached u64::MAX")))
    }

    fn handle_worker_lost(
        &mut self,
        message: &str,
        lost_experiments: HashMap<String, experiments::Queued>,
        lost_imports: HashMap<String, Vec<String>>,
        branch_deadline: Option<Instant>,
    ) {
        if let Some(id) = self.queue.active.clone() {
            self.add_output(&id, error_output(message));
            self.recovery.unknown_runs.push(id.clone());
            self.finish_run_with_branch_deadline(
                &id,
                Outcome::Unknown,
                PauseReason::WorkerLost,
                true,
                branch_deadline,
            );
            self.results.clear();
            self.emit("worker_lost", Some(&id), None, Some(error_output(message)));
        } else if let Some(id) = self.queue.order.last().cloned() {
            if self.queue.pause.is_none() {
                self.queue.pause = Some(Pause {
                    id: new_id(),
                    run: id.clone(),
                    reason: PauseReason::WorkerLost,
                    submitted_revision: None,
                    current_revision: None,
                });
            }
            self.results.clear();
            self.emit("worker_lost", Some(&id), None, Some(error_output(message)));
        } else {
            self.results.clear();
            self.emit("worker_lost", None, None, Some(error_output(message)));
        }
        let mut canceled = Vec::new();
        self.queue.pending.retain(|id| {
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
            if let Some(record) = self.runs.get_mut(&id) {
                record.run.outputs.push(error_output(reason));
                record.run.outcome = Some(Outcome::Canceled);
            }
            self.emit("run_canceled", Some(&id), None, None);
        }
        self.prune_runs(None);
        self.replay.invalidate();
    }

    fn retire_corrupted_worker(&mut self, message: &str) {
        let lost_experiments = std::mem::take(&mut self.guided.experiments);
        let lost_imports = std::mem::take(&mut self.guided.imports);
        self.branch.last = None;
        self.guided = AgentState::default();
        let old_generation = self.supervisor.worker_generation;
        let old_worker = self.supervisor.worker.take();
        if let Some(ref worker) = old_worker {
            // Sever the socket synchronously first so Python sees EOF immediately and cannot
            // receive or execute an incomplete/corrupted frame.
            worker.shutdown_socket();
        }
        self.supervisor.clear_live_kernel_state();
        self.vars_generation += 1;
        // Fail pending worker RPCs before incrementing `worker_generation` (with `worker == None`
        // so exploration cleanup never writes to the corrupted socket), stamping every inserted
        // `ExpiredCheckpointOp` with `old_generation`.
        self.fail_pending_worker_rpcs_nonblocking();
        self.supervisor.worker_generation += 1;
        self.supervisor.kernel_generation += 1;
        if let Some(old_worker) = old_worker {
            // Retire the worker process in the background so Colab's 40s shutdown timeout never
            // blocks the session thread.
            self.supervisor
                .register_retiring_worker(old_generation, false);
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
        // Use immediate/zero lock deadline for branch finish during worker retirement so an
        // inspection timeout reply never blocks on `family.lock`.
        self.handle_worker_lost(
            message,
            lost_experiments,
            lost_imports,
            Some(Instant::now()),
        );
    }

    fn worker_init_in_flight(&self) -> bool {
        self.exclusive_op.is_worker_init()
    }

    fn ensure_expired_checkpoint_capacity(&self) -> Result<(), Fault> {
        self.supervisor.ensure_expired_checkpoint_capacity()
    }

    fn has_live_delete_rpc_for(&self, checkpoint_id: &str) -> bool {
        self.supervisor.has_live_delete_rpc_for(checkpoint_id)
    }

    fn clear_expired_delete_for(&mut self, checkpoint_id: &str) {
        self.supervisor.clear_expired_delete_for(checkpoint_id);
    }

    fn unwrap_at_notebook(&self, request: Request) -> Result<Request, Fault> {
        let Request::AtNotebook {
            path,
            expected_session,
            request,
        } = request
        else {
            return Ok(request);
        };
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
        if !request.at_notebook_allowed() {
            return Err(Fault::invalid("unsupported notebook tool request"));
        }
        Ok(*request)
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
        let inner = match self.unwrap_at_notebook(request.request) {
            Ok(inner) => inner,
            Err(fault) => {
                let _ = response.send(Reply::Error {
                    cause: fault.cause,
                    code: fault.code.into(),
                    message: fault.message,
                });
                return;
            }
        };
        if let Some(deferred) = self.try_defer_worker_rpc(&inner, &request.actor, request_deadline)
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
                    self.supervisor.pending_worker_rpcs.insert(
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
        let Some(response) =
            self.try_defer_async_request(&inner, &request.actor, response, request_deadline)
        else {
            return;
        };
        let reply = self.request(inner, &request.actor);
        if self.stop {
            // Close admission, signal cancellation of active/background jobs, release the branch
            // slot, and reap the active worker (bounded by worker `shutdown_timeout` <= 40s so
            // in-flight Colab exploration kernels are released cleanly before Stop returns) before
            // replying, without blocking `Request::Stop` behind background Colab allocations,
            // catalog locks, or `drain_shutdown_messages` (`Session::run()` enters `finish_shutdown`
            // immediately afterwards).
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
        crate::connections::list_effective_connections_from(self.config.connections_path.as_deref())
    }

    fn resolve_sql_connection(
        &self,
        name: Option<&str>,
    ) -> Result<crate::connections::ConnectionConfig> {
        crate::connections::resolve_connection_config_from(
            self.config.connections_path.as_deref(),
            name,
        )
    }

    fn load_schema_cache(
        &self,
        connection: &str,
    ) -> Result<Option<crate::connections::SchemaCache>> {
        if self.branch.child() || self.supervisor.backend != crate::colab::KernelBackend::Local {
            return Ok(None);
        }
        if let Some(dir) = self.config.schema_cache_dir.as_deref() {
            let path = crate::connections::SchemaCache::cache_path_in(dir, connection);
            return crate::connections::SchemaCache::load_from(&path);
        }
        crate::connections::SchemaCache::load(connection)
    }

    fn save_schema_cache(&self, cache: &crate::connections::SchemaCache) {
        if self.branch.child() || self.supervisor.backend != crate::colab::KernelBackend::Local {
            return;
        }
        if let Some(dir) = self.config.schema_cache_dir.as_deref() {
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
        match request {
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
                let req_id = new_id();
                let send_result = {
                    let Some(worker) = self
                        .supervisor
                        .worker
                        .as_ref()
                        .filter(|w| w.info().extended)
                    else {
                        return Some(Ok(DeferredWorkerRpc::Fallthrough));
                    };
                    worker.inspect_vars_with_deadline(&req_id, WORKER_RPC_TIMEOUT, request_deadline)
                };
                match send_result {
                    Ok(remaining) => Some(Ok(DeferredWorkerRpc::Pending {
                        request_id: req_id,
                        kind: WorkerRpcKind::Variables,
                        timeout: remaining,
                    })),
                    Err(err) => {
                        if err.is_partial_write() {
                            self.retire_corrupted_worker(&format!(
                                "Python worker socket write timed out mid-frame during variable inspection: {err}"
                            ));
                        }
                        if err.is_timed_out() || err.is_partial_write() {
                            Some(Ok(DeferredWorkerRpc::Immediate(Box::new(
                                Reply::Variables(Vec::new()),
                            ))))
                        } else {
                            Some(Ok(DeferredWorkerRpc::Fallthrough))
                        }
                    }
                }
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
                let req_id = new_id();
                let send_result = {
                    let Some(worker) = self
                        .supervisor
                        .worker
                        .as_ref()
                        .filter(|w| w.info().extended)
                    else {
                        return Some(Ok(DeferredWorkerRpc::Fallthrough));
                    };
                    worker.complete_with_deadline(
                        &req_id,
                        &code,
                        *line,
                        *col,
                        WORKER_RPC_TIMEOUT,
                        request_deadline,
                    )
                };
                match send_result {
                    Ok(remaining) => Some(Ok(DeferredWorkerRpc::Pending {
                        request_id: req_id,
                        kind: WorkerRpcKind::Complete,
                        timeout: remaining,
                    })),
                    Err(err) => {
                        if err.is_partial_write() {
                            self.retire_corrupted_worker(&format!(
                                "Python worker socket write timed out mid-frame during completion: {err}"
                            ));
                        }
                        if err.is_timed_out() || err.is_partial_write() {
                            Some(Ok(DeferredWorkerRpc::Immediate(Box::new(
                                Reply::Completions(Vec::new()),
                            ))))
                        } else {
                            Some(Ok(DeferredWorkerRpc::Fallthrough))
                        }
                    }
                }
            }
            Request::IntrospectSchema {
                connection,
                refresh,
            } => {
                if request_deadline.is_some_and(|d| Instant::now() >= d) {
                    return Some(Err(Fault {
                        cause: Some(ErrorCause::Disconnected),
                        code: "unavailable",
                        message: format!(
                            "schema introspection for '{connection}' timed out before resolving connection"
                        ),
                    }));
                }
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
                let cred_deadline = match request_deadline {
                    Some(deadline) => {
                        let now = Instant::now();
                        let effective =
                            deadline.min(now + crate::connections::DEFAULT_PASSWORD_CMD_TIMEOUT);
                        if now >= effective {
                            return Some(Err(Fault {
                                cause: Some(ErrorCause::Disconnected),
                                code: "unavailable",
                                message: format!(
                                    "schema introspection for '{}' timed out before resolving credentials",
                                    config.name
                                ),
                            }));
                        }
                        effective
                    }
                    None => Instant::now() + crate::connections::DEFAULT_PASSWORD_CMD_TIMEOUT,
                };
                let spec = match config.resolve_for_worker_with_deadline(
                    self.supervisor.backend.is_colab(),
                    cred_deadline,
                ) {
                    Ok(spec) => spec,
                    Err(err) => {
                        let timed_out = is_timeout_error(&err)
                            || request_deadline.is_some_and(|d| Instant::now() >= d);
                        if timed_out {
                            return Some(Err(Fault {
                                cause: Some(ErrorCause::Disconnected),
                                code: "unavailable",
                                message: format!(
                                    "schema introspection for '{}' timed out while resolving credentials: {err:#}",
                                    config.name
                                ),
                            }));
                        }
                        return Some(Err(Fault::invalid(format!("{err:#}"))));
                    }
                };
                if request_deadline.is_some_and(|d| Instant::now() >= d) {
                    return Some(Err(Fault {
                        cause: Some(ErrorCause::Disconnected),
                        code: "unavailable",
                        message: format!(
                            "schema introspection for '{}' timed out before starting worker",
                            config.name
                        ),
                    }));
                }
                if let Err(err) = self.ensure_worker_with_deadline(request_deadline) {
                    let timed_out = is_timeout_error(&err)
                        || request_deadline.is_some_and(|d| Instant::now() >= d);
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
                let req_id = new_id();
                let send_result = {
                    let Some(worker) = self
                        .supervisor
                        .worker
                        .as_ref()
                        .filter(|w| w.info().extended)
                    else {
                        return Some(Err(Fault::invalid(
                            "schema introspection requires an updated Python worker runtime",
                        )));
                    };
                    worker.introspect_schema_with_deadline(
                        &req_id,
                        Some(&spec),
                        SCHEMA_RPC_TIMEOUT,
                        request_deadline,
                    )
                };
                match send_result {
                    Ok(remaining) => Some(Ok(DeferredWorkerRpc::Pending {
                        request_id: req_id,
                        kind: WorkerRpcKind::IntrospectSchema {
                            connection: config.name,
                        },
                        timeout: remaining,
                    })),
                    Err(err) => {
                        if err.is_partial_write() {
                            self.retire_corrupted_worker(&format!(
                                "Python worker socket write timed out mid-frame during schema introspection: {err}"
                            ));
                        }
                        if err.is_timed_out()
                            || request_deadline.is_some_and(|d| Instant::now() >= d)
                        {
                            Some(Err(Fault {
                                cause: Some(ErrorCause::Disconnected),
                                code: "unavailable",
                                message: format!(
                                    "schema introspection for '{}' timed out before dispatch: {err:#}",
                                    config.name
                                ),
                            }))
                        } else {
                            Some(Err(Fault::invalid(format!("{err:#}"))))
                        }
                    }
                }
            }
            _ => None,
        }
    }

    fn expire_worker_rpcs(&mut self) -> bool {
        let now = Instant::now();
        let mut expired_any = false;
        if !self.supervisor.pending_worker_rpcs.is_empty() {
            let expired: Vec<String> = self
                .supervisor
                .pending_worker_rpcs
                .iter()
                .filter(|(_, pending)| now >= pending.deadline)
                .map(|(id, _)| id.clone())
                .collect();
            for id in expired {
                if let Some(pending) = self.supervisor.pending_worker_rpcs.remove(&id) {
                    self.send_empty_worker_rpc(Some(&id), pending, true);
                    expired_any = true;
                }
            }
        }
        if self.remote_cleanups.expire_in_flight(now, &mut self.branch) {
            expired_any = true;
        }
        expired_any
    }

    fn fail_pending_worker_rpcs(&mut self) {
        for (id, pending) in std::mem::take(&mut self.supervisor.pending_worker_rpcs) {
            self.send_empty_worker_rpc(Some(&id), pending, false);
        }
    }

    fn has_checkpoint_in_flight(&self) -> bool {
        self.exclusive_op.is_checkpoint_async() || self.supervisor.has_pending_checkpoint_rpc()
    }

    fn try_defer_async_request(
        &mut self,
        request: &Request,
        actor: &str,
        response: SyncSender<Reply>,
        request_deadline: Option<Instant>,
    ) -> Option<SyncSender<Reply>> {
        let inner = match request {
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
                let Some(runtime_name) = self.supervisor.backend.runtime_name().map(str::to_owned)
                else {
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
                let Some(runtime_name) = self.supervisor.backend.runtime_name().map(str::to_owned)
                else {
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
                let op_id = match validate_drive_sync_operation_id(operation_id.as_deref()) {
                    Ok(id) => id,
                    Err(fault) => {
                        send_fault(response, fault);
                        return None;
                    }
                };
                let record_rejected_pull = |session: &mut Self,
                                            op_id: &Option<String>,
                                            message: &str,
                                            emit: bool|
                 -> bool {
                    if *pull
                        && !session.exclusive_op.is_drive_sync()
                        && let Some(id) = op_id
                    {
                        session.last_drive_pull_outcome = Some(DrivePullCompletion {
                            operation_id: id.clone(),
                            committed: false,
                            discard_drafts: false,
                        });
                        if emit {
                            session.emit(
                                "drive_sync_failed",
                                None,
                                Some(actor),
                                Some(error_output(message)),
                            );
                        }
                        return true;
                    }
                    false
                };
                if self.recovery.pending.is_some() {
                    let fault =
                        Fault::conflict("resolve pending notebook recovery before making changes");
                    record_rejected_pull(self, &op_id, &fault.message, true);
                    send_fault(response, fault);
                    return None;
                }
                if let Err(fault) = self.require_not_reopen_required() {
                    record_rejected_pull(self, &op_id, &fault.message, true);
                    send_fault(response, fault);
                    return None;
                }
                if let Err(fault) = self.guard_inherited(inner) {
                    record_rejected_pull(self, &op_id, &fault.message, true);
                    send_fault(response, fault);
                    return None;
                }
                if !matches!(self.exclusive_op, ExclusiveOp::Idle)
                    || self.has_checkpoint_in_flight()
                {
                    let fault = Fault::conflict(
                        "wait for the in-flight sync, backend switch, or checkpoint operation to finish",
                    );
                    record_rejected_pull(self, &op_id, &fault.message, true);
                    send_fault(response, fault);
                    return None;
                }
                let Some(path) = self.config.path.clone() else {
                    let fault =
                        Fault::conflict("save the notebook before syncing with Google Drive");
                    record_rejected_pull(self, &op_id, &fault.message, true);
                    send_fault(response, fault);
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
                        record_rejected_pull(self, &op_id, &fault.message, true);
                        send_fault(response, fault);
                        return None;
                    }
                    if let Some(expected_id) = expected_file_id.as_deref()
                        && let Err(error) =
                            crate::drive::verify_expected_file_id(&path, expected_id)
                    {
                        let fault = Fault::from(error);
                        let recorded = record_rejected_pull(self, &op_id, &fault.message, false);
                        self.refresh_drive_link_after_failure(
                            &path,
                            actor,
                            &fault.message,
                            recorded,
                        );
                        send_fault(response, fault);
                        return None;
                    }
                    if let Err(fault) = self.ensure_drive_pull_safe(&path, discard_local, actor) {
                        record_rejected_pull(self, &op_id, &fault.message, true);
                        send_fault(response, fault);
                        return None;
                    }
                    let expected_revision = expected_revision.unwrap_or(self.revision);
                    let expected_file_hash = self.file_hash.clone();
                    let expected_draft_generation =
                        expected_draft_generation.unwrap_or(self.presence.draft_generation);
                    let expected_file_id = expected_file_id.clone();
                    self.exclusive_op = ExclusiveOp::DriveSync {
                        operation_id: op_id,
                    };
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
                    // Snapshot file bytes & SHA-256 synchronously before spawning upload, verifying
                    // `expected_file_id` against the captured manifest before contacting Drive
                    // regardless of `force`.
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
                    self.exclusive_op = ExclusiveOp::DriveSync {
                        operation_id: op_id,
                    };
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
                if self.recovery.pending.is_some() {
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
                if !matches!(self.exclusive_op, ExclusiveOp::Idle)
                    || self.has_checkpoint_in_flight()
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
                            if self
                                .supervisor
                                .pending_release_runtimes
                                .contains(&normalized)
                            {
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
                let python_verified = self.supervisor.python_verified;
                let explicit_python = self.config.explicit_python.clone();
                let initial_python = self.config.python.clone();
                let cwd = self.config.cwd.clone();
                let child = self.branch.child();
                let current_runtime = self.supervisor.backend.runtime_name().map(str::to_owned);
                let target = target.clone();
                let commands = self.commands.clone();
                let actor_owned = actor.to_owned();
                let handle = thread::spawn(move || {
                    let mut deferred_cleanup: Option<(
                        Option<Worker>,
                        Option<crate::colab::OwnedColabAllocation>,
                    )> = None;
                    let result = (|| -> Result<PreparedBackendSwitch> {
                        let (python, discovered_python) = if python_verified {
                            (initial_python, None)
                        } else {
                            let (version, resolved) = python::resolve_python_with_version_deadline(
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
                                // Defer cleanup when ownership is unconfirmed (to emit the skipped-
                                // deletion outcome cleanly) or when remaining budget is below
                                // deletion_timeout (45s) + reply_margin (5s) so the failure reply
                                // stays within the request deadline.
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
                                let (rt, owned_alloc) =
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
                                allocation = Some(owned_alloc);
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
                self.exclusive_op = ExclusiveOp::BackendSwitch {
                    cancel,
                    task: Some(handle),
                };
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
                        self.supervisor.pending_worker_rpcs.insert(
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
                        op_id,
                    })) => {
                        self.exclusive_op = ExclusiveOp::CheckpointProbe;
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
                                    op_id,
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
                        self.exclusive_op = ExclusiveOp::CheckpointReconnect {
                            cancel,
                            task: Some(handle),
                        };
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
                        self.supervisor.pending_worker_rpcs.insert(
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
                let op_id = self.exclusive_op.finish_drive_sync();
                let outcome = (|| -> Response {
                    let staged = result?;
                    if self.stop {
                        return Err(Fault::conflict("session is closing"));
                    }
                    if self.recovery.pending.is_some() {
                        return Err(Fault::conflict(
                            "resolve pending notebook recovery before making changes",
                        ));
                    }
                    self.require_not_reopen_required()?;
                    if self.config.path.as_ref() != Some(&path)
                        || self.revision != expected_revision
                        || self.file_hash != expected_file_hash
                        || self.presence.draft_generation != expected_draft_generation
                    {
                        return Err(Fault::conflict(
                            "notebook or drafts changed while pulling from Google Drive; pull cancelled without overwriting local changes",
                        ));
                    }
                    self.ensure_drive_pull_safe(&path, discard_local, &actor)?;
                    let bumped_revisions =
                        self.compute_drive_pull_revisions(staged.parsed_notebook())?;
                    let expected_local = match self.file_hash.as_deref() {
                        Some(hash) => crate::drive::ExpectedLocalFile::Digest(hash.to_owned()),
                        None => crate::drive::ExpectedLocalFile::MustBeAbsent,
                    };
                    let committed = crate::drive::commit_drive_pull_checked_with_revisions(
                        staged,
                        discard_local,
                        &bumped_revisions,
                        &expected_local,
                    )?;
                    self.finish_committed_drive_pull(committed, op_id.clone(), &actor)
                })();
                let reply = match outcome {
                    Ok(reply) => reply,
                    Err(fault) => {
                        if let Some(id) = op_id {
                            self.last_drive_pull_outcome = Some(DrivePullCompletion {
                                operation_id: id,
                                committed: false,
                                discard_drafts: false,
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
                let _ = self.exclusive_op.finish_drive_sync();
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
                            // do not attach A's Drive metadata to B, but still emit a state-change
                            // event so subscribers observe `drive_sync_in_flight: false` and
                            // `drive_sync_operation_id: None` for B.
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
                self.exclusive_op.finish_backend_switch();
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
                            .filter(|name| self.supervisor.pending_release_runtimes.contains(name))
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
                                self.supervisor.python_version = Some(version);
                                self.supervisor.python_verified = true;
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
                    self.supervisor
                        .pending_release_runtimes
                        .remove(&crate::colab::normalize_runtime_name(name));
                }
                match result {
                    Ok(Some(deleted)) => {
                        let detail = format!(
                            "Background cleanup confirmed deletion of timed-out Colab runtime {deleted}."
                        );
                        self.supervisor.last_colab_cleanup = Some(detail.clone());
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
                            self.supervisor.last_colab_cleanup = Some(detail.clone());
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
                        self.supervisor.last_colab_cleanup = Some(detail.clone());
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
                op_id,
                deadline,
                result,
                respond,
            } => {
                self.exclusive_op.finish_checkpoint_probe();
                let reply = self.finish_colab_delete_probe_with_deadline(
                    &checkpoint_id,
                    &runtime_name,
                    op_id.as_deref(),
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
                if let Some(handle) = self.exclusive_op.finish_checkpoint_reconnect() {
                    self.supervisor.park_background_handle(handle);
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
                if self.supervisor.mark_old_worker_exited(generation) {
                    self.reconcile_expired_checkpoints(Some(generation));
                }
            }
            AsyncResult::WorkerForwarderClosed { generation } => {
                if self.supervisor.mark_forwarder_closed(generation) {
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
                // Track runtime name as undergoing background release before replying so a
                // concurrent `SwitchBackend(ColabExisting)` cannot reattach while deletion runs.
                self.supervisor
                    .pending_release_runtimes
                    .insert(name.to_owned());
                // Reply immediately within the client request deadline, before dropping the worker
                // or running remote deletion in the background release task.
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
                // Unconfirmed allocation (`created: false`): skip automatic deletion and report
                // the final outcome immediately with manual verification/stop instructions.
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
                self.supervisor.last_colab_cleanup = Some(detail.clone());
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
        self.fail_worker_rpc(
            request_id,
            pending,
            RpcFailMode::TimeoutOrDisconnect { timed_out },
        );
    }

    fn fail_pending_worker_rpcs_nonblocking(&mut self) {
        for (req_id, pending) in std::mem::take(&mut self.supervisor.pending_worker_rpcs) {
            self.fail_worker_rpc(Some(&req_id), pending, RpcFailMode::NonblockingRetirement);
        }
    }

    fn fail_pending_worker_rpcs_for_shutdown(&mut self) {
        for (req_id, pending) in std::mem::take(&mut self.supervisor.pending_worker_rpcs) {
            self.fail_worker_rpc(Some(&req_id), pending, RpcFailMode::Shutdown);
        }
    }

    fn fail_worker_rpc(
        &mut self,
        request_id: Option<&str>,
        pending: PendingWorkerRpc,
        mode: RpcFailMode,
    ) {
        let worker_generation = self.supervisor.worker_generation;
        let reply = match pending.kind {
            WorkerRpcKind::Exploration { creation } => {
                if let Some(ref id) = creation {
                    let removed = self.guided.owners.remove(id).is_some();
                    if removed && matches!(mode, RpcFailMode::TimeoutOrDisconnect { .. }) {
                        // Cleanup is queued behind the worker's pending creation request.
                        let _ = self.request_exploration_close(id);
                    }
                }
                let message = match mode {
                    RpcFailMode::Shutdown => "session is closing",
                    RpcFailMode::TimeoutOrDisconnect { .. }
                    | RpcFailMode::NonblockingRetirement => {
                        if self.supervisor.backend.is_colab() && creation.is_some() {
                            "Colab Explore kernel startup timed out or the runtime disconnected."
                        } else {
                            "The experiment did not respond. Check the runtime connection."
                        }
                    }
                };
                Reply::Error {
                    code: "unavailable".into(),
                    cause: Some(ErrorCause::Disconnected),
                    message: message.into(),
                }
            }
            WorkerRpcKind::Variables => Reply::Variables(Vec::new()),
            WorkerRpcKind::Complete => Reply::Completions(Vec::new()),
            WorkerRpcKind::IntrospectSchema { connection } => {
                let message = match mode {
                    RpcFailMode::Shutdown => format!(
                        "schema introspection for '{connection}' interrupted because session is closing"
                    ),
                    RpcFailMode::TimeoutOrDisconnect { .. }
                    | RpcFailMode::NonblockingRetirement => format!(
                        "schema introspection for '{connection}' timed out or worker disconnected"
                    ),
                };
                Reply::Error {
                    code: "unavailable".into(),
                    message,
                    cause: Some(ErrorCause::Disconnected),
                }
            }
            WorkerRpcKind::CheckpointCapture(pending_capture) => {
                let runtime_name = pending_capture
                    .backend
                    .runtime_name()
                    .map(crate::colab::normalize_runtime_name);
                if let Some(req_id) = request_id {
                    self.supervisor.expired_checkpoints.insert(
                        req_id.to_owned(),
                        ExpiredCheckpointOp::Capture {
                            checkpoint_id: pending_capture.checkpoint_id.clone(),
                            backend: pending_capture.backend.clone(),
                            runtime_name,
                            worker_generation,
                            late_manifest_sha256: None,
                            deadline: pending.deadline,
                        },
                    );
                }
                match mode {
                    RpcFailMode::Shutdown => {
                        if let Some((review_id, reviewer)) = pending_capture.review {
                            self.finalize_deferred_branch_review(&review_id, &reviewer, false);
                        }
                        Reply::Error {
                            code: "unavailable".into(),
                            cause: Some(ErrorCause::Disconnected),
                            message: "checkpoint interrupted or worker unavailable".into(),
                        }
                    }
                    RpcFailMode::TimeoutOrDisconnect { .. }
                    | RpcFailMode::NonblockingRetirement => self.fail_async_capture(
                        *pending_capture,
                        "checkpoint interrupted or worker unavailable".into(),
                    ),
                }
            }
            WorkerRpcKind::CheckpointDownload {
                checkpoint_id,
                op_id,
            } => {
                if let Some(req_id) = request_id {
                    self.supervisor.expired_checkpoints.insert(
                        req_id.to_owned(),
                        ExpiredCheckpointOp::Download {
                            checkpoint_id: checkpoint_id.clone(),
                            op_id: op_id.clone(),
                            worker_generation,
                            deadline: pending.deadline,
                        },
                    );
                }
                match mode {
                    RpcFailMode::TimeoutOrDisconnect { .. } => self.fail_async_download(
                        &checkpoint_id,
                        op_id.as_deref(),
                        "checkpoint download interrupted or worker unavailable".into(),
                        Some(pending.deadline),
                    ),
                    RpcFailMode::NonblockingRetirement => {
                        self.branch.clear_active_point_op(&checkpoint_id);
                        self.branch
                            .defer_download_clear(&checkpoint_id, op_id.as_deref());
                        self.branch
                            .defer_download_cleanup(&checkpoint_id, op_id.as_deref());
                        Reply::Error {
                            code: "unavailable".into(),
                            cause: Some(ErrorCause::Disconnected),
                            message: "checkpoint download interrupted or worker unavailable".into(),
                        }
                    }
                    RpcFailMode::Shutdown => {
                        self.branch.clear_active_point_op(&checkpoint_id);
                        self.branch
                            .defer_download_clear(&checkpoint_id, op_id.as_deref());
                        Reply::Error {
                            code: "unavailable".into(),
                            cause: Some(ErrorCause::Disconnected),
                            message: "checkpoint download interrupted or worker unavailable".into(),
                        }
                    }
                }
            }
            WorkerRpcKind::CheckpointDelete {
                checkpoint_id,
                op_id,
            } => {
                if let Some(req_id) = request_id {
                    self.supervisor.expired_checkpoints.insert(
                        req_id.to_owned(),
                        ExpiredCheckpointOp::Delete {
                            checkpoint_id: checkpoint_id.clone(),
                            op_id: op_id.clone(),
                            worker_generation,
                            deadline: pending.deadline,
                        },
                    );
                }
                match mode {
                    RpcFailMode::TimeoutOrDisconnect { timed_out: _ } => self
                        .fail_async_delete_unresolved(
                            &checkpoint_id,
                            op_id.as_deref(),
                            format!(
                                "checkpoint {checkpoint_id} deletion timed out or worker disconnected; checkpoint remains in an unresolved deleting state (blocking pin and branch) until confirmed by the worker, reconciled, or pruned with `--prune`"
                            ),
                            Some(pending.deadline),
                        ),
                    RpcFailMode::NonblockingRetirement => {
                        self.branch.mark_unresolved_delete(&checkpoint_id);
                        let detail = format!(
                            "checkpoint {checkpoint_id} deletion interrupted by corrupted worker retirement; retaining persistent unresolved deletion marker and deferring catalog reconciliation"
                        );
                        self.branch.report(&detail);
                        Reply::Error {
                            code: "unavailable".into(),
                            cause: Some(ErrorCause::Disconnected),
                            message: detail,
                        }
                    }
                    RpcFailMode::Shutdown => {
                        self.branch.mark_unresolved_delete(&checkpoint_id);
                        Reply::Error {
                            code: "unavailable".into(),
                            cause: Some(ErrorCause::Disconnected),
                            message: format!(
                                "checkpoint {checkpoint_id} deletion interrupted because session is closing; remaining reconciliation deferred to shutdown"
                            ),
                        }
                    }
                }
            }
        };
        self.complete_worker_rpc(pending.recipient, reply);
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
            .supervisor
            .expired_checkpoints
            .iter()
            .filter(|(_, op)| {
                let worker_gen = op.worker_generation();
                !matches!(op, ExpiredCheckpointOp::Delete { .. })
                    && !self.supervisor.retiring_workers.contains_key(&worker_gen)
                    && max_generation.is_none_or(|max_gen| worker_gen <= max_gen)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for key in ready_keys {
            if let Some(op) = self.supervisor.expired_checkpoints.remove(&key) {
                match op {
                    ExpiredCheckpointOp::Capture {
                        checkpoint_id,
                        backend,
                        runtime_name,
                        late_manifest_sha256,
                        ..
                    } => {
                        let capture_deadline = max_generation.map(|_| Instant::now());
                        self.cleanup_expired_capture_with_deadline(
                            &checkpoint_id,
                            &backend,
                            runtime_name.as_deref(),
                            late_manifest_sha256.as_deref(),
                            capture_deadline,
                        );
                    }
                    ExpiredCheckpointOp::Download {
                        checkpoint_id,
                        op_id,
                        ..
                    } => {
                        let download_deadline = max_generation.map(|_| Instant::now());
                        self.cleanup_expired_download_with_deadline(
                            &checkpoint_id,
                            op_id.as_deref(),
                            download_deadline,
                        );
                    }
                    ExpiredCheckpointOp::Delete { .. } => unreachable!(),
                }
            }
        }
        let reconcile_deadline = max_generation.map(|_| Instant::now());
        let _ = self
            .branch
            .reconcile_deferred_ops(&self.config.id, reconcile_deadline);
        self.flush_pending_remote_capture_cleanup_removals_with_deadline(reconcile_deadline);
        // Drop `Delete` tracking keys from exited generations (no late reply can arrive from an
        // exited worker) while preserving `PendingOpKind::Deleting` / `branch.unresolved_deletes`
        // so pin and branch remain blocked until reconciled or pruned.
        self.supervisor.expired_checkpoints.retain(|_, op| {
            let worker_gen = op.worker_generation();
            !(matches!(op, ExpiredCheckpointOp::Delete { .. })
                && !self.supervisor.retiring_workers.contains_key(&worker_gen)
                && max_generation.is_none_or(|max_gen| worker_gen <= max_gen))
        });
        self.remote_cleanups.reconcile_exited_workers(
            |gen_id| self.supervisor.retiring_workers.contains_key(&gen_id),
            max_generation,
            &mut self.branch,
        );
    }

    fn close_admission_and_stop_worker_for_shutdown(&mut self) {
        self.exclusive_op.request_cancel();
        if self.queue.active.is_some()
            && let Some(worker) = self.supervisor.worker.as_ref()
        {
            let _ = worker.interrupt();
        }
        self.replay.close();
        if self.discard {
            let _ = self.recovery.journal.clear(&self.recovery.path);
            if self.config.path.is_none()
                && let Some(path) = self.untitled_backing_path_for(&self.notebook)
            {
                let _ = storage::remove(&path);
            }
            self.discard = false;
        }
        let socket = ipc::session_socket(&self.config.root, &self.config.id);
        let _ = storage::remove(&socket);
        // Release the OS lease file in memory without taking `queue.lock`;
        // `finish_shutdown()` performs blocking queue.lock cleanup after `Reply::Ok`.
        self.branch.release_lease_nonblocking();
        // Terminate and reap the worker before replying to Stop or running expired-checkpoint
        // cleanup so in-flight Colab exploration kernels are cleanly released (within Stop's 50s
        // timeout) and the worker cannot write late checkpoint files afterwards. Fail pending
        // worker RPCs in memory only (avoiding `catalog.lock`), preserving dispatched deletion and
        // capture request IDs so `finish_shutdown()` drains queued receipts before reconciliation.
        let had_worker = self.supervisor.worker.take().is_some();
        let active_gen = self.supervisor.worker_generation;
        self.fail_pending_worker_rpcs_for_shutdown();
        if had_worker && self.supervisor.has_active_forwarder(active_gen) {
            self.supervisor.retiring_workers.insert(
                active_gen,
                RetiringWorkerState {
                    process_exited: true,
                    forwarder_closed: false,
                },
            );
        }
        self.supervisor.kernel_pid = None;
        self.supervisor.kernel_rss_bytes = None;
        self.supervisor.stdin_prompt = None;
    }

    pub(super) fn require_not_reopen_required(&self) -> Result<(), Fault> {
        if let Some(reason) = &self.reopen_required {
            return Err(Fault::changed(ErrorCause::FileChanged, reason.clone()));
        }
        Ok(())
    }

    fn request(&mut self, request: Request, actor: &str) -> Response {
        let request = self.unwrap_at_notebook(request)?;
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
            if self.queue.batch_requests.contains_key(key) {
                return Err(Fault::conflict(
                    "request ID was already used with different input",
                ));
            }
            if let Some((previous, id)) = self.queue.requests.get(key) {
                if previous != &request {
                    return Err(Fault::conflict(
                        "request ID was already used with different input",
                    ));
                }
                if self.runs.contains_key(id) {
                    return Ok(if metadata {
                        self.run_reply(id)?
                    } else {
                        Reply::Run(self.runs[id].run.clone())
                    });
                }
            }
        }

        if self.reopen_required.is_some() && request.blocked_while_reopen_required() {
            self.require_not_reopen_required()?;
        }
        if self.recovery.pending.is_some() && request.is_mutating() {
            return Err(Fault::conflict(
                "resolve pending notebook recovery before making changes",
            ));
        }
        let reply = self.apply(request, actor, None)?;
        if let (Some(key), Some(original), Reply::Run(run)) = (key, original, &reply) {
            self.queue.requests.insert(key, (original, run.id.clone()));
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
            Request::FindReview { item } => return self.find_review(&item, actor),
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
            Request::AtNotebook { .. } => {
                unreachable!("Request::AtNotebook is unwrapped at router entry")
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
                if revision != base_revision && !self.queue.requests.contains_key(&request_id) {
                    let own_edit = self.history.edits.latest(&cell).is_some_and(|change| {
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
                    self.history
                        .edits
                        .page(cell.as_deref(), before.as_deref(), limit)
                        .ok_or_else(|| Fault::missing("edit cursor not found"))?,
                )
            }
            Request::GetEdit { id } => Reply::Edit(
                self.history
                    .edits
                    .get(&id)
                    .ok_or_else(|| Fault::missing("edit not found"))?
                    .detail
                    .clone(),
            ),
            Request::SubmitCell { submission } => self.submit_cell(submission, actor)?,
            Request::Ping => Reply::Ok,
            Request::Status => Reply::Status(self.status()),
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
                self.queue
                    .order
                    .iter()
                    .map(|id| {
                        let record = &self.runs[id];
                        RunEntry {
                            id: id.clone(),
                            cell: record.run.cell.clone(),
                            actor: Actor {
                                id: record.run.actor.clone(),
                                kind: record.actor_kind,
                            },
                        }
                    })
                    .collect(),
            ),
            Request::Runs => Reply::Runs(
                self.queue
                    .order
                    .iter()
                    .map(|id| self.runs[id].run.clone())
                    .collect(),
            ),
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
                                    .and_then(|record| record.run.outputs.get(index))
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
                if !self.presence.editors.contains_key(actor) {
                    return Err(Fault::invalid("editor attachment required"));
                }
                if self.config.lifetime == Lifetime::Editor && self.presence.editors.len() == 1 {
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
                self.queue.kept.retain(|_, kept_cell| kept_cell != &cell);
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
            Request::ColabUpload { .. } | Request::ColabDownload { .. } => {
                return Err(Fault::invalid(
                    "Colab file transfer requires async session dispatch",
                ));
            }
            Request::DriveSync { .. } => {
                return Err(Fault::invalid(
                    "Google Drive sync requires async session dispatch",
                ));
            }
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
                if let Some(cell_id) = self.queue.kept.get(&id).cloned() {
                    if let Some(cell) = self.notebook.cells.iter().find(|entry| entry.id == cell_id)
                    {
                        return Ok(Reply::Cell(self.cell_view(cell)));
                    }
                    self.queue.kept.remove(&id);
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
                self.queue.kept.insert(id, cell.id.clone());
                Reply::Cell(cell)
            }
            Request::Cancel { id } => {
                self.cancel(&id, actor)?;
                Reply::Run(self.get_run(&id)?.clone())
            }
            Request::Interrupt { id } => {
                if self.queue.active.as_deref() != Some(&id) {
                    return Err(Fault::conflict("run is not active"));
                }
                self.supervisor
                    .worker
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
                self.queue.pause = None;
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
                if !self.presence.editors.contains_key(actor) {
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
                    self.history.undo_stack.clear();
                    self.history.redo_stack.clear();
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
                        || self.recovery.pending.is_some()
                        || !self.presence.recovered_drafts.is_empty()
                        || !self.presence.drafts.is_empty()
                        || self.queue.active.is_some()
                        || !self.queue.pending.is_empty())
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
        if let Some(previous) = self.history.edits.request(&id) {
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
        if let Some((previous, reply)) = self.history.unchanged_edits.get(&id) {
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
            .history
            .edits
            .request(&id)
            .map(|record| record.detail.change.id.clone());
        let result = Reply::EditApplied {
            cell,
            revision,
            edit,
        };
        if matches!(result, Reply::EditApplied { edit: None, .. }) {
            self.history
                .unchanged_edits
                .insert(id, (hash, result.clone()));
        }
        Ok(result)
    }

    fn set_draft(&mut self, actor: &str, draft: Option<Draft>) -> Result<()> {
        if self.presence.drafts.get(actor) == draft.as_ref() {
            return Ok(());
        }
        let recovered = draft
            .as_ref()
            .and_then(|draft| {
                self.presence
                    .recovered_drafts
                    .iter()
                    .position(|candidate| candidate == draft)
            })
            .map(|index| (index, self.presence.recovered_drafts.remove(index)));
        let previous = match draft {
            Some(draft) => self.presence.drafts.insert(actor.into(), draft),
            None => self.presence.drafts.remove(actor),
        };
        let entry = Entry::Draft {
            actor: actor.to_owned(),
            value: self.presence.drafts.get(actor).cloned(),
            claimed: recovered.as_ref().map(|(index, _)| *index),
        };
        if let Err(error) = self.persist(entry) {
            match previous {
                Some(draft) => {
                    self.presence.drafts.insert(actor.into(), draft);
                }
                None => {
                    self.presence.drafts.remove(actor);
                }
            }
            if let Some((index, draft)) = recovered {
                self.presence.recovered_drafts.insert(index, draft);
            }
            return Err(error);
        }
        self.presence.draft_generation += 1;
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
        if self.has_checkpoint_in_flight() || !matches!(self.exclusive_op, ExclusiveOp::Idle) {
            return Err(Fault::conflict(
                "wait for the in-flight backend switch, sync, or checkpoint operation to finish",
            ));
        }
        if let Some(path) = python {
            let (version, resolved) =
                python::resolve_python_with_version(Some(&path), &self.config.cwd)?;
            self.config.explicit_python = Some(resolved.clone());
            self.config.python = resolved;
            self.supervisor.python_version = Some(version);
            self.supervisor.python_verified = true;
            self.supervisor.backend = crate::colab::KernelBackend::Local;
            self.supervisor.pending_colab_restart = false;
            self.persist_config()?;
        } else if self.supervisor.backend.is_colab() {
            self.supervisor.pending_colab_restart = true;
        }
        self.branch.last = None;
        // Clear worker-dependent explorations/previews/pending reviews while keeping
        // session-level `self.review_outcomes` intact for mutation idempotency and GetReview.
        self.guided = AgentState::default();
        let old_generation = self.supervisor.worker_generation;
        self.supervisor.worker_generation += 1;
        self.supervisor.kernel_generation += 1;
        // Drop and reap the old worker before reconciling expired checkpoint files so late writes
        // cannot survive cleanup; if its forwarder is still active, wait for `WorkerForwarderClosed`
        // so queued late capture receipts are not dropped.
        let had_worker = self.supervisor.worker.take().is_some();
        self.fail_pending_worker_rpcs();
        if had_worker && self.supervisor.has_active_forwarder(old_generation) {
            self.supervisor.retiring_workers.insert(
                old_generation,
                RetiringWorkerState {
                    process_exited: true,
                    forwarder_closed: false,
                },
            );
        } else {
            self.reconcile_expired_checkpoints(Some(old_generation));
        }
        self.supervisor.clear_live_kernel_state();
        self.vars_generation += 1;
        if let Some(active) = self.queue.active.clone() {
            self.finish_run(&active, Outcome::Interrupted, PauseReason::RunFailed, false);
        }
        while let Some(pending_id) = self.queue.pending.pop_front() {
            if let Some(record) = self.runs.get_mut(&pending_id) {
                record.run.outcome = Some(Outcome::Canceled);
            }
            self.emit("run_canceled", Some(&pending_id), Some(actor), None);
        }
        self.queue.pause = None;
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
        // Keep session-level `self.review_outcomes` across backend switches.
        self.guided = AgentState::default();
        let old_generation = self.supervisor.worker_generation;
        self.supervisor.worker_generation += 1;
        self.supervisor.kernel_generation += 1;
        let old_worker = self.supervisor.worker.take();
        self.fail_pending_worker_rpcs();
        self.supervisor.clear_live_kernel_state();
        self.supervisor.pending_colab_restart = false;
        self.supervisor.backend = next_backend;
        if let Some((worker, rx)) = next_worker {
            self.install_worker_with_deadline(worker, op_deadline);
            if let Some(rx) = rx {
                self.spawn_worker_forwarder(self.supervisor.worker_generation, rx);
            }
        }
        // Perform old worker shutdown separately from the switch deadline so switching away from
        // a slow Colab kernel does not stall the committed switch response; reconcile old-generation
        // expired checkpoint files only after both process exit and forwarder drain complete.
        if let Some(old_worker) = old_worker {
            self.supervisor
                .register_retiring_worker(old_generation, false);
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
        if let Some(active) = self.queue.active.clone() {
            self.finish_run(&active, Outcome::Interrupted, PauseReason::RunFailed, false);
        }
        while let Some(pending_id) = self.queue.pending.pop_front() {
            if let Some(record) = self.runs.get_mut(&pending_id) {
                record.run.outcome = Some(Outcome::Canceled);
            }
            self.emit("run_canceled", Some(&pending_id), Some(actor), None);
        }
        self.queue.pause = None;
        self.execution_count = 0;
        self.results.clear();
        self.prune_runs(None);
        self.emit("backend_switched", None, Some(actor), None);
        self.replay.invalidate();
        Reply::Snapshot(self.snapshot())
    }

    fn switch_backend(&mut self, target: crate::colab::KernelTarget, actor: &str) -> Response {
        if self.has_checkpoint_in_flight() || !matches!(self.exclusive_op, ExclusiveOp::Idle) {
            return Err(Fault::conflict(
                "wait for the in-flight backend switch, sync, or checkpoint operation to finish",
            ));
        }
        let crate::colab::KernelTarget::Local { python } = target else {
            return Err(Fault::invalid(
                "non-local backend switch requires async session dispatch",
            ));
        };
        if let Some(path) = python {
            let (version, resolved) =
                python::resolve_python_with_version(Some(&path), &self.config.cwd)?;
            self.config.explicit_python = Some(resolved.clone());
            self.config.python = resolved;
            self.supervisor.python_version = Some(version);
            self.supervisor.python_verified = true;
            self.persist_config()?;
        }
        Ok(self.finish_backend_switch(crate::colab::KernelBackend::Local, None, actor))
    }

    fn ensure_drive_pull_safe(
        &self,
        path: &Path,
        discard_local: bool,
        actor: &str,
    ) -> Result<(), Fault> {
        if self.queue.active.is_some()
            || !self.queue.pending.is_empty()
            || self.queue.pause.is_some()
        {
            return Err(Fault::conflict(
                "wait for active or queued runs to finish before pulling from Google Drive",
            ));
        }
        if !self.presence.recovered_drafts.is_empty() {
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
            if !self.presence.drafts.is_empty() {
                return Err(Fault::conflict(
                    "discard or commit active editor drafts before pulling from Google Drive",
                ));
            }
        } else if self.presence.drafts.keys().any(|owner| owner != actor) {
            return Err(Fault::conflict(
                "another editor has active drafts; save or discard them before pulling from Google Drive",
            ));
        }
        match self.file_hash.as_deref() {
            Some(expected_hash) => {
                let bytes = match fs::read(path) {
                    Ok(bytes) => bytes,
                    Err(error) if error.kind() == ErrorKind::NotFound => {
                        return Err(Fault::changed(
                            ErrorCause::FileChanged,
                            "local notebook was removed on disk; save a copy or reopen before pulling from Google Drive",
                        ));
                    }
                    Err(error) => {
                        return Err(anyhow::Error::from(error)
                            .context("read local notebook before pulling from Google Drive")
                            .into());
                    }
                };
                if storage::digest(&bytes) != expected_hash {
                    return Err(Fault::changed(
                        ErrorCause::FileChanged,
                        "local notebook changed on disk; save a copy or reopen before pulling from Google Drive",
                    ));
                }
            }
            None => match fs::symlink_metadata(path) {
                Ok(_) => {
                    return Err(Fault::changed(
                        ErrorCause::FileChanged,
                        "local notebook was created on disk; save a copy or reopen before pulling from Google Drive",
                    ));
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(anyhow::Error::from(error)
                        .context("check local notebook before pulling from Google Drive")
                        .into());
                }
            },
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
            && self.presence.draft_generation != expected_gen
        {
            return Err(Fault::conflict(
                "drafts changed before pulling from Google Drive; pull cancelled without overwriting new editor drafts",
            ));
        }
        Ok(())
    }

    /// Compute final monotonic cell source revisions for an incoming Drive pull before writing
    /// anything to disk:
    /// - Uses `highest_reserved_revisions` (which retains deleted cell IDs and retained stale
    ///   `result_revision` values) for new edits, changed content, and ABA remove+restore.
    /// - Uses `checked_add(1)` so `u64::MAX` is rejected cleanly before replacing the notebook.
    /// - For unchanged source/kind/SQL metadata (e.g. output-only Drive pull), preserves the
    ///   cell's current `source_revision` (`old_rev`, without bumping it to a higher retained
    ///   stale `result_revision`), allocating a higher revision only if `old_rev` itself would
    ///   collide with an incoming stale `result_revision`.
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
            let incoming_stale = cell.result_revision().filter(|&r| r != incoming_rev);
            let highest_reserved = self.highest_reserved_revisions.get(&cell.id).copied();
            if let Some(&(old_cell, old_rev)) = old_cells.get(cell.id.as_str()) {
                let reserved_floor = highest_reserved
                    .unwrap_or(0)
                    .max(old_rev)
                    .max(old_cell.result_revision().unwrap_or(0));
                let source_or_meta_changed = cell.source != old_cell.source
                    || cell.kind != old_cell.kind
                    || cell.sql_connection() != old_cell.sql_connection()
                    || cell.sql_into() != old_cell.sql_into();
                if source_or_meta_changed {
                    let bump_floor = reserved_floor.max(incoming_stale.unwrap_or(0));
                    if incoming_rev <= bump_floor {
                        let bumped = bump_floor.checked_add(1).ok_or_else(|| {
                            Fault::conflict(format!(
                                "cell '{}' source revision reached u64::MAX and cannot be bumped during Google Drive pull",
                                cell.id
                            ))
                        })?;
                        bumped_revisions.insert(cell.id.clone(), bumped);
                    }
                } else if incoming_rev < old_rev {
                    // Code and SQL metadata did not change (e.g. output-only pull where remote
                    // dropped or carried a lower `source_revision`): preserve the cell's current
                    // `source_revision` (`old_rev`) without bumping it to `reserved_floor`.
                    if incoming_stale == Some(old_rev) {
                        let bump_floor = reserved_floor.max(old_rev);
                        let bumped = bump_floor.checked_add(1).ok_or_else(|| {
                            Fault::conflict(format!(
                                "cell '{}' source revision reached u64::MAX and cannot be bumped during Google Drive pull",
                                cell.id
                            ))
                        })?;
                        bumped_revisions.insert(cell.id.clone(), bumped);
                    } else {
                        bumped_revisions.insert(cell.id.clone(), old_rev);
                    }
                }
            } else if let Some(prev_reserved) = highest_reserved {
                // Cell ID previously existed in this session and was deleted (ABA remove+restore):
                // advance beyond its highest reserved revision and any incoming stale
                // `result_revision`.
                let bump_floor = prev_reserved.max(incoming_stale.unwrap_or(0));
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
        op_id: Option<String>,
        actor: &str,
    ) -> Response {
        let post_commit_error = match committed.status {
            crate::drive::DrivePullCommitStatus::Clean => None,
            crate::drive::DrivePullCommitStatus::ManifestWriteFailed(err) => Some(err.context(
                "notebook was replaced and reloaded from Google Drive, but saving the local Drive sync manifest failed",
            )),
            crate::drive::DrivePullCommitStatus::DurabilitySyncFailed {
                error,
                external_conflict: true,
            } => Some(error.context(
                "notebook was replaced by Google Drive pull before directory durability sync failed, and an external concurrent write modified the file",
            )),
            crate::drive::DrivePullCommitStatus::DurabilitySyncFailed {
                error,
                external_conflict: false,
            } => Some(error.context(
                "notebook was replaced and reloaded from Google Drive, but directory durability sync failed",
            )),
            crate::drive::DrivePullCommitStatus::ExternalRestoreFailed { error, .. } => {
                Some(error.context(
                    "notebook was replaced by Google Drive pull during a concurrent external write, and restoring the displaced external file failed",
                ))
            }
        };
        self.reload_after_drive_pull(
            committed.notebook,
            committed.written_sha256,
            committed.outcome,
            post_commit_error.as_ref().map(|err| format!("{err:#}")),
            op_id,
            actor,
        )
    }

    fn reload_after_drive_pull(
        &mut self,
        mut notebook: Notebook,
        hash: String,
        mut outcome: crate::drive::DriveSyncOutcome,
        sync_failure: Option<String>,
        op_id: Option<String>,
        actor: &str,
    ) -> Response {
        // Apply session revision monotonicity (`compute_drive_pull_revisions` +
        // `highest_reserved_revisions` + fresh `result_revision` translation) to the notebook being
        // installed, including when an external concurrent write substituted a different on-disk
        // notebook whose cell IDs collide with prior revisions (ABA protection).
        let adjusted_revisions = match self.compute_drive_pull_revisions(&notebook) {
            Ok(revisions) => revisions,
            Err(rev_err) => {
                // Disk replacement already committed (e.g. external concurrent write collided with a
                // `u64::MAX` cell revision). Record the actual disk hash, preserve conflict and
                // local drafts, lock the session until reopened, and return
                // `DriveSyncCommittedWithError` so callers know disk changed.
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
                if let Some(id) = op_id {
                    self.last_drive_pull_outcome = Some(DrivePullCompletion {
                        operation_id: id,
                        committed: true,
                        discard_drafts: false,
                    });
                }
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
        self.notebook = notebook;
        self.record_all_current_revisions();
        self.file_hash = Some(hash);
        self.revision += 1;
        if !revisions_adjusted {
            self.saved = self.revision;
        }
        self.results.clear();
        self.history.undo_stack.clear();
        self.history.redo_stack.clear();
        self.queue.kept.clear();
        if !outcome.conflict && self.presence.drafts.remove(actor).is_some() {
            self.presence.draft_generation += 1;
        }
        self.loaded_output_generation = self.sequence + 1;
        self.cell_output_generations.clear();
        if let Err(error) = self.checkpoint() {
            self.recovery.checkpoint_required = true;
            self.emit(
                "recovery_error",
                None,
                None,
                Some(error_output(&format!("{error:#}"))),
            );
        }
        self.drive = Some(outcome.drive.clone());
        if let Some(id) = op_id {
            self.last_drive_pull_outcome = Some(DrivePullCompletion {
                operation_id: id,
                committed: true,
                discard_drafts: !outcome.conflict,
            });
        }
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
            // Advance stream sequence first with updated `SessionState` (`drive` and
            // `drive_sync_in_flight: false`) and then invalidate replay when the link changed so
            // subscribers caught up at the prior sequence receive a fresh `Projection`.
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
        if self.queue.requests.contains_key(&request_id) {
            return Err(Fault::conflict(
                "request ID was already used with different input",
            ));
        }
        if let Some((previous, ids)) = self.queue.batch_requests.get(&request_id) {
            if previous != &original {
                return Err(Fault::conflict(
                    "request ID was already used with different input",
                ));
            }
            if ids.iter().all(|id| self.runs.contains_key(id)) {
                return Ok(Reply::Runs(
                    ids.iter().map(|id| self.runs[id].run.clone()).collect(),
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
        self.queue
            .batch_requests
            .insert(request_id, (original, ids));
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
            worker_generation: self.supervisor.worker_generation,
            kernel_generation: self.supervisor.kernel_generation,
            undo: None,
            cells: self.notebook.cells.clone(),
            revisions: self.revisions.clone(),
            results: self.results.clone(),
            kept: self.queue.kept.clone(),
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
        Self::retain_structure(&mut self.history.undo_stack, snapshot);
        self.history.redo_stack.clear();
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
        self.queue.kept.retain(|_, kept_cell| kept_cell != &next_id);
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
        // Validate revision bump before mutating cell metadata so u64::MAX overflow leaves
        // `sql_connection` and `sql_into` untouched.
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
        let Some(current) = self.supervisor.stdin_prompt.as_ref() else {
            return Err(Fault::conflict("no pending stdin prompt for run"));
        };
        if self.queue.active.as_deref() != Some(run.as_str()) || current.run != run {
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
            .supervisor
            .worker
            .as_ref()
            .ok_or_else(|| Fault::conflict("Python interpreter is unavailable"))?;
        if worker.info().extended {
            worker.stdin_reply(&run, &text)?;
        }
        self.supervisor.stdin_prompt = None;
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
            && expected_generation != self.supervisor.kernel_generation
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
            if let Some(&last_seq) = self.supervisor.widget_update_sequences.get(&key)
                && seq <= last_seq
            {
                return Ok(Reply::Ok);
            }
            let Some(worker) = self.supervisor.worker.as_ref() else {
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
            self.supervisor.widget_update_sequences.insert(key, seq);
        } else if let Some(worker) = self.supervisor.worker.as_ref()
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
            result.is_none() && (!cell.outputs.is_empty() || cell.result_revision().is_some()),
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
            .presence
            .drafts
            .values()
            .chain(&self.presence.recovered_drafts)
            .map(|draft| draft.cell.clone().unwrap_or_else(|| "new_cell".into()))
            .collect();
        drafts.sort();
        drafts.dedup();
        drafts
    }

    fn status(&self) -> SessionStatus {
        SessionStatus {
            id: self.config.id.clone(),
            path: None,
            path_digest: self
                .config
                .path
                .as_deref()
                .map(|p| storage::digest(p.as_os_str().as_encoded_bytes())),
            event: self.sequence,
            kernel_generation: self.supervisor.kernel_generation,
            drive_sync_in_flight: self.exclusive_op.is_drive_sync(),
            drive_sync_operation_id: self
                .exclusive_op
                .drive_sync_operation_id()
                .map(str::to_owned),
            last_drive_pull_outcome: self.last_drive_pull_outcome.clone(),
        }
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
        snapshot.draft_generation = self.presence.draft_generation;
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
        let sql = cell.as_ref().and_then(|cell_id| {
            self.notebook
                .cells
                .iter()
                .find(|c| &c.id == cell_id)
                .and_then(SqlRunSpec::from_cell)
        });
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
        let actor_kind = self.actor_kind(actor);
        self.runs
            .insert(id.clone(), RunRecord::new(run.clone(), actor_kind, sql));
        self.queue.order.push(id.clone());
        self.queue.pending.push_back(id.clone());
        self.emit("run_queued", Some(&id), Some(actor), None);
        run
    }

    fn get_run(&self, id: &str) -> std::result::Result<&Run, Fault> {
        self.runs
            .get(id)
            .map(|record| &record.run)
            .ok_or_else(|| Fault::missing("run not found"))
    }

    fn cancel(&mut self, id: &str, actor: &str) -> std::result::Result<(), Fault> {
        let position = self
            .queue
            .pending
            .iter()
            .position(|pending| pending == id)
            .ok_or_else(|| Fault::conflict("run is not waiting"))?;
        self.queue.pending.remove(position);
        self.guided.experiments.remove(id);
        self.guided.imports.remove(id);
        self.runs
            .get_mut(id)
            .expect("pending run exists")
            .run
            .outcome = Some(Outcome::Canceled);
        if self
            .queue
            .pause
            .as_ref()
            .is_some_and(|pause| pause.run == id && pause.reason == PauseReason::SourceChanged)
        {
            self.queue.pause = None;
        }
        self.emit("run_canceled", Some(id), Some(actor), None);
        self.prune_runs(Some(id));
        Ok(())
    }

    fn current_pause(&self) -> Option<Pause> {
        let mut pause = self.queue.pause.clone()?;
        if pause.reason == PauseReason::SourceChanged {
            pause.current_revision = self.runs[&pause.run]
                .run
                .cell
                .as_ref()
                .and_then(|cell| self.revisions.get(cell))
                .copied();
        }
        Some(pause)
    }

    fn require_pause(&self, id: &str) -> std::result::Result<Pause, Fault> {
        self.queue
            .pause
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
                let record = self.runs.get_mut(&pause.run).expect("paused run");
                let id = record.run.cell.as_deref().expect("source pause has cell");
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
                record.sql = SqlRunSpec::from_cell(cell);
                record.run.source = cell.source.clone();
                record.run.revision = current;
            }
        }
        self.queue.pause = None;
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
            || self.queue.active.is_some()
            || self.has_checkpoint_in_flight()
            || !matches!(self.exclusive_op, ExclusiveOp::Idle)
        {
            return;
        }
        let Some(id) = self
            .queue
            .pending
            .front()
            .filter(|_| self.queue.pause.is_none())
            .cloned()
        else {
            if self.branch.waiting
                && let Err(error) = self.branch.slot(&self.config, false)
            {
                self.branch.report(error);
            }
            return;
        };
        let record = &self.runs[&id];
        let run = &record.run;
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
                    && SqlRunSpec::from_cell(stored) == record.sql
            });
            if !matches {
                if let Err(error) = self.branch.slot(&self.config, false) {
                    self.branch.report(error);
                }
                self.queue.pause = Some(Pause {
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
                self.queue.pending.pop_front();
                self.queue.active = Some(id.clone());
                self.add_output(&id, error_output(&format!("Branch queue: {error:#}")));
                self.finish(&id, Outcome::Failed, PauseReason::RunFailed);
                return;
            }
        }
        self.queue.pending.pop_front();
        self.queue.active = Some(id.clone());
        let start = self
            .save_live_cell(&id)
            .and_then(|_| self.persist(Entry::Start { run: id.clone() }))
            .and_then(|_| self.start_run(&id));
        match start {
            Ok(()) => {
                let record = self.runs.get_mut(&id).expect("active run");
                record.mark_started(Instant::now(), self.supervisor.kernel_generation);
                if record.run.cell.is_some() {
                    self.execution_count += 1;
                }
                self.emit("run_started", Some(&id), None, None);
            }
            Err(error) => {
                self.add_output(&id, error_output(&format!("{error:#}")));
                self.finish(&id, Outcome::Failed, PauseReason::RunFailed);
            }
        }
    }

    fn history_state(&self) -> Result<PathBuf> {
        match &self.config.state_dir {
            Some(dir) => Ok(dir.clone()),
            None => storage::state_dir(),
        }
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
            self.recovery
                .path
                .with_file_name(format!("untitled-{id}.tb")),
        )
    }

    fn save_live_cell(&mut self, id: &str) -> Result<()> {
        if self.runs[id].run.cell.is_some() {
            let actor = self.runs[id].run.actor.clone();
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
            self.recovery.checkpoint_required |= executions::history_id(&self.notebook).is_none();
            self.notebook = notebook;
        }
        Ok(())
    }

    fn record_live_start(&mut self, id: &str) -> Result<()> {
        let record = &self.runs[id];
        let run = &record.run;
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
                generation: self.supervisor.worker_generation,
                backend: self.supervisor.backend.clone(),
                python_version: self.supervisor.python_version.clone(),
            }),
            summary: ExecutionSummary {
                id: id.into(),
                cell: cell_id.clone(),
                revision: run.revision.context("live run lacks a cell revision")?,
                actor: Actor {
                    id: run.actor.clone(),
                    kind: record.actor_kind,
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
        self.queue.active_execution = Some(receipt);
        Ok(())
    }

    fn ensure_worker(&mut self) -> Result<()> {
        self.ensure_worker_with_deadline(None)
    }

    fn ensure_worker_with_deadline(&mut self, deadline: Option<Instant>) -> Result<()> {
        if self.supervisor.worker.is_none() {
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
            let (worker, rx) = match self.launch_worker_with_deadline(
                &self.supervisor.backend.clone(),
                self.supervisor.pending_colab_restart,
                deadline,
            ) {
                Ok(pair) => pair,
                Err(err) => {
                    if let Err(status_err) =
                        self.branch.restore_status_with_deadline(false, deadline)
                    {
                        self.branch.report(status_err);
                    }
                    return Err(err);
                }
            };
            let restore_result = self.branch.restore_with_deadline(&worker, deadline);
            if let Err(err) = restore_result {
                // Hand the ready worker (whose graceful shutdown timeout can be up to 40s for
                // Colab) to background retirement before returning so failed startup does not
                // block the session thread in `Worker::drop`.
                self.retire_uninstalled_worker(worker);
                if let Err(status_err) = self.branch.restore_status_with_deadline(false, deadline) {
                    self.branch.report(status_err);
                }
                return Err(err);
            }
            if let Err(status_err) = self.branch.restore_status_with_deadline(true, deadline) {
                self.branch.report(status_err);
            }
            self.branch.last = None;
            self.supervisor.worker_generation += 1;
            self.supervisor.pending_colab_restart = false;
            self.install_worker_with_deadline(worker, deadline);
            self.spawn_worker_forwarder(self.supervisor.worker_generation, rx);
        }
        Ok(())
    }

    fn ensure_python_verified_with_deadline(&mut self, deadline: Option<Instant>) -> Result<()> {
        if !self.supervisor.python_verified {
            let (version, resolved) = match deadline {
                Some(deadline) => python::resolve_python_with_version_deadline(
                    self.config.explicit_python.as_deref(),
                    &self.config.cwd,
                    deadline,
                )?,
                None => python::resolve_python_with_version(
                    self.config.explicit_python.as_deref(),
                    &self.config.cwd,
                )?,
            };
            self.config.python = resolved;
            self.supervisor.python_version = Some(version);
            self.supervisor.python_verified = true;
            let _ = self.persist_config();
        }
        Ok(())
    }

    fn spawn_worker_forwarder(&mut self, generation: u64, rx: Receiver<WorkerEvent>) {
        self.supervisor
            .spawn_forwarder(generation, rx, self.commands.clone());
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

    pub(in crate::session) fn is_remote_capture_cleanup_completed(
        &self,
        checkpoint_id: &str,
        runtime_name: &str,
        manifest_sha256: &str,
    ) -> bool {
        self.remote_cleanups
            .is_completed(checkpoint_id, runtime_name, manifest_sha256)
    }

    pub(in crate::session) fn record_unresolved_remote_capture_cleanup_with_deadline(
        &mut self,
        entry: UnresolvedRemoteCaptureCleanup,
        deadline: Option<Instant>,
    ) {
        self.remote_cleanups
            .record(entry, &mut self.branch, deadline);
    }

    fn has_pending_deferred_local_work(&self) -> bool {
        self.remote_cleanups.has_pending_local_work()
            || self.branch.has_pending_deferred_reconciliation()
    }

    fn flush_deferred_local_work_nonblocking(&mut self) {
        if self.remote_cleanups.has_pending_removals() {
            self.remote_cleanups
                .flush_pending_removals(&mut self.branch, Some(Instant::now()));
        }
        if self.remote_cleanups.has_dirty() {
            self.remote_cleanups
                .persist_dirty(&mut self.branch, Some(Instant::now()));
        }
        if self.branch.has_pending_deferred_reconciliation() {
            let _ = self
                .branch
                .reconcile_deferred_ops(&self.config.id, Some(Instant::now()));
        }
    }

    pub(in crate::session) fn flush_pending_remote_capture_cleanup_removals_with_deadline(
        &mut self,
        deadline: Option<Instant>,
    ) {
        self.remote_cleanups
            .flush_pending_removals(&mut self.branch, deadline);
    }

    fn persist_unresolved_remote_capture_cleanups(&mut self) {
        self.remote_cleanups
            .persist_all_for_shutdown(&mut self.branch);
    }

    pub(in crate::session) fn dispatch_remote_capture_cleanup_with_deadline(
        &mut self,
        checkpoint_id: &str,
        runtime_name: &str,
        manifest_sha256: &str,
        op_deadline: Option<Instant>,
    ) -> bool {
        self.remote_cleanups.dispatch(
            checkpoint_id,
            runtime_name,
            manifest_sha256,
            &self.supervisor.backend,
            self.supervisor.worker.as_ref(),
            self.supervisor.worker_generation,
            &self.branch,
            op_deadline,
        )
    }

    fn finish_remote_capture_cleanup(
        &mut self,
        cleanup: InFlightRemoteCaptureCleanup,
        generation: u64,
        result: Value,
        error: Option<String>,
    ) {
        self.remote_cleanups
            .finish_rpc(cleanup, generation, result, error, &mut self.branch);
    }

    pub(in crate::session) fn install_worker_with_deadline(
        &mut self,
        worker: Worker,
        op_deadline: Option<Instant>,
    ) {
        let info = worker.info();
        self.supervisor.kernel_pid = Some(info.pid);
        self.supervisor.kernel_rss_bytes = info.rss_bytes;
        if let Some(version) = &info.python_version {
            self.supervisor.python_version = Some(version.clone());
        }
        if let (crate::colab::KernelBackend::Colab { kernel_id, .. }, Some(remote_kernel_id)) =
            (&mut self.supervisor.backend, &info.kernel_id)
        {
            *kernel_id = Some(remote_kernel_id.clone());
        }
        self.supervisor.worker = Some(worker);
        self.remote_cleanups.dispatch_pending_for_runtime(
            &self.supervisor.backend,
            self.supervisor.worker.as_ref(),
            self.supervisor.worker_generation,
            &self.branch,
            op_deadline,
        );
    }

    fn start_run(&mut self, id: &str) -> Result<()> {
        let exploration = self.take_experiment(id);
        self.ensure_worker()?;
        if self.runs[id].run.cell.is_none() {
            let worker = self
                .supervisor
                .worker
                .as_mut()
                .context("No experiment worker")?;
            let source = &self.runs[id].run.source;
            if let Some(exploration) = exploration {
                return worker.execute_experiment(id, &exploration, source);
            }
            let names = self.guided.imports.remove(id).unwrap_or_default();
            return worker.execute_one_shot(id, source, &names);
        }
        let sql = if let Some(sql) = self.runs[id].sql.clone() {
            ensure!(
                self.supervisor
                    .worker
                    .as_ref()
                    .expect("worker exists")
                    .info()
                    .extended,
                "SQL cell execution requires an updated Python worker runtime"
            );
            let config = self.resolve_sql_connection(sql.connection.as_deref())?;
            Some((
                config.worker_spec(self.supervisor.backend.is_colab())?,
                sql.into,
            ))
        } else {
            None
        };
        self.record_live_start(id)?;
        let source = &self.runs[id].run.source;
        let worker = self.supervisor.worker.as_mut().expect("worker exists");
        if let Some((spec, into)) = &sql {
            worker.execute_sql(id, source, Some(spec), into.as_deref())
        } else {
            worker.execute(id, source)
        }
    }

    fn take_experiment(&mut self, id: &str) -> Option<String> {
        let experiment = self.guided.experiments.remove(id)?;
        self.queue.active_experiment = experiment.notebook;
        Some(experiment.exploration)
    }

    fn on_worker(&mut self, generation: u64, event: WorkerEvent) {
        if generation != self.supervisor.worker_generation || self.supervisor.worker.is_none() {
            // Preserve expired checkpoint cleanup responsibilities across worker generation changes:
            // handle late checkpoint replies or disconnect notifications from earlier workers.
            match event {
                WorkerEvent::Checkpoint {
                    request_id,
                    result,
                    error,
                } => {
                    if let Some(cleanup) = self.remote_cleanups.take_rpc(&request_id) {
                        self.finish_remote_capture_cleanup(cleanup, generation, result, error);
                    } else if self.supervisor.retiring_workers.contains_key(&generation) {
                        // Keep late capture/download receipts attached to the retiring worker
                        // generation until both process exit (`OldWorkerExited`) and forwarder
                        // drain (`WorkerForwarderClosed`) complete so local files are not cleaned
                        // up while the process is alive and late captures are not dropped.
                        if let Some(ExpiredCheckpointOp::Capture {
                            checkpoint_id,
                            worker_generation,
                            late_manifest_sha256,
                            ..
                        }) = self.supervisor.expired_checkpoints.get_mut(&request_id)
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
                            self.supervisor.expired_checkpoints.get(&request_id),
                            Some(ExpiredCheckpointOp::Delete {
                                worker_generation,
                                ..
                            }) if *worker_generation == generation
                        ) && let Some(expired) =
                            self.supervisor.expired_checkpoints.remove(&request_id)
                        {
                            self.handle_expired_checkpoint_event(expired, result, error);
                        }
                    } else if self
                        .supervisor
                        .expired_checkpoints
                        .get(&request_id)
                        .is_some_and(|op| op.worker_generation() == generation)
                        && let Some(expired) =
                            self.supervisor.expired_checkpoints.remove(&request_id)
                    {
                        self.handle_expired_checkpoint_event(expired, result, error);
                    }
                }
                WorkerEvent::Disconnected(_)
                    // Keep expired-checkpoint cleanup records while a retiring worker process is
                    // still alive (socket shutdown happens before child exit).
                    if !self.supervisor.retiring_workers.contains_key(&generation) =>
                {
                    self.reconcile_expired_checkpoints(Some(generation));
                }
                _ => {}
            }
            return;
        }
        match event {
            WorkerEvent::Output { run, output } if self.queue.active.as_deref() == Some(&run) => {
                self.add_output(&run, output)
            }
            WorkerEvent::Finished {
                run,
                outcome,
                rss_bytes,
            } if self.queue.active.as_deref() == Some(&run) => {
                if let Some(rss) = rss_bytes {
                    self.supervisor.kernel_rss_bytes = Some(rss);
                }
                self.supervisor.stdin_prompt = None;
                if self.runs[&run].run.cell.is_some() {
                    self.vars_generation += 1;
                }
                self.finish(&run, outcome, PauseReason::RunFailed)
            }
            WorkerEvent::StdinRequest {
                run,
                prompt,
                password,
            } if self.queue.active.as_deref() == Some(&run) => {
                self.supervisor.stdin_prompt_sequence += 1;
                self.supervisor.stdin_prompt = Some(StdinPrompt {
                    run: run.clone(),
                    prompt,
                    password,
                    sequence: self.supervisor.stdin_prompt_sequence,
                });
                self.emit("stdin_requested", Some(&run), None, None);
            }
            WorkerEvent::Exploration {
                request_id,
                result,
                error,
            } => {
                self.guided.colab_kernel_requests.remove(&request_id);
                if let Some(pending) = self.supervisor.pending_worker_rpcs.remove(&request_id) {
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
                if let Some(pending) = self.supervisor.pending_worker_rpcs.remove(&request_id) {
                    self.complete_worker_rpc(pending.recipient, Reply::Variables(variables));
                }
            }
            WorkerEvent::Completions { request_id, items } => {
                if let Some(pending) = self.supervisor.pending_worker_rpcs.remove(&request_id) {
                    self.complete_worker_rpc(pending.recipient, Reply::Completions(items));
                }
            }
            WorkerEvent::Schema {
                request_id,
                tables,
                error,
            } => {
                if let Some(pending) = self.supervisor.pending_worker_rpcs.remove(&request_id) {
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
                if let Some(pending) = self.supervisor.pending_worker_rpcs.remove(&request_id) {
                    let deadline = Some(pending.deadline);
                    let reply = match pending.kind {
                        WorkerRpcKind::CheckpointCapture(capture) => {
                            self.finish_async_capture(*capture, result, error, deadline)
                        }
                        WorkerRpcKind::CheckpointDownload {
                            checkpoint_id,
                            op_id,
                        } => self.finish_async_download(
                            &checkpoint_id,
                            op_id.as_deref(),
                            result,
                            error,
                            deadline,
                        ),
                        WorkerRpcKind::CheckpointDelete {
                            checkpoint_id,
                            op_id,
                        } => self.finish_async_delete(
                            &checkpoint_id,
                            op_id.as_deref(),
                            result,
                            error,
                            deadline,
                        ),
                        _ => Reply::Error {
                            code: "invalid".into(),
                            message: "unexpected checkpoint event".into(),
                            cause: None,
                        },
                    };
                    self.complete_worker_rpc(pending.recipient, reply);
                } else if let Some(expired) =
                    self.supervisor.expired_checkpoints.remove(&request_id)
                {
                    self.handle_expired_checkpoint_event(expired, result, error);
                } else if let Some(cleanup) = self.remote_cleanups.take_rpc(&request_id) {
                    self.finish_remote_capture_cleanup(cleanup, generation, result, error);
                }
            }
            WorkerEvent::Disconnected(message) => {
                let lost_experiments = std::mem::take(&mut self.guided.experiments);
                let lost_imports = std::mem::take(&mut self.guided.imports);
                self.branch.last = None;
                // Keep session-level `self.review_outcomes` across worker disconnects.
                self.guided = AgentState::default();
                let exited_generation = self.supervisor.worker_generation;
                drop(self.supervisor.worker.take());
                self.supervisor.clear_live_kernel_state();
                self.supervisor.kernel_generation += 1;
                self.vars_generation += 1;
                self.fail_pending_worker_rpcs();
                self.reconcile_expired_checkpoints(Some(exited_generation));
                self.handle_worker_lost(&message, lost_experiments, lost_imports, None);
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
                deadline,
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
                self.cleanup_expired_capture_with_deadline(
                    &checkpoint_id,
                    &backend,
                    runtime_name.as_deref(),
                    manifest,
                    Some(deadline),
                );
            }
            ExpiredCheckpointOp::Download {
                checkpoint_id,
                op_id,
                deadline,
                ..
            } => {
                self.cleanup_expired_download_with_deadline(
                    &checkpoint_id,
                    op_id.as_deref(),
                    Some(deadline),
                );
            }
            ExpiredCheckpointOp::Delete {
                checkpoint_id,
                op_id,
                deadline,
                ..
            } => {
                self.finish_expired_delete(
                    &checkpoint_id,
                    op_id.as_deref(),
                    result,
                    error,
                    Some(deadline),
                );
            }
        }
    }

    fn add_output(&mut self, id: &str, output: Output) {
        self.runs
            .get_mut(id)
            .expect("active run")
            .run
            .outputs
            .push(output);
        self.emit("run_output", Some(id), None, None);
    }

    fn finish(&mut self, id: &str, outcome: Outcome, reason: PauseReason) {
        self.finish_run(id, outcome, reason, true);
    }

    fn finish_run(&mut self, id: &str, outcome: Outcome, reason: PauseReason, allow_pause: bool) {
        self.finish_run_with_branch_deadline(id, outcome, reason, allow_pause, None);
    }

    fn finish_run_with_branch_deadline(
        &mut self,
        id: &str,
        outcome: Outcome,
        reason: PauseReason,
        allow_pause: bool,
        branch_deadline: Option<Instant>,
    ) {
        let experiment = self.queue.active_experiment.take();
        let experiment_state = experiment.as_ref().map(|_| self.history_state());
        let record = self.runs.get_mut(id).expect("active run");
        let duration_ms = record.mark_finished(outcome);
        let actor_kind = record.actor_kind;
        let run = &record.run;
        let record_error = self
            .queue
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
        self.queue.active = None;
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
                        kind: actor_kind,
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
            self.recovery.checkpoint_required = true;
            self.add_output(id, error_output(&format!("recovery: {error:#}")));
        }
        if let Some(error) = record_error {
            self.add_output(id, error_output(&format!("execution history: {error:#}")));
        }
        if let Some(error) = experiment_error {
            self.add_output(id, error_output(&format!("experiment history: {error:#}")));
        }
        if let Err(error) = self.branch_finished_with_deadline(id, outcome, branch_deadline) {
            self.branch.report(&error.message);
            self.emit(
                "checkpoint_failed",
                Some(id),
                None,
                Some(error_output(&error.message)),
            );
        }
        if let Err(error) = self
            .branch
            .slot_release_with_deadline(&self.config, branch_deadline)
        {
            self.branch.report(error);
        }
        let should_pause = allow_pause
            && (matches!(reason, PauseReason::WorkerLost) || !self.queue.pending.is_empty());
        let will_pause = outcome != Outcome::Succeeded && should_pause;
        if will_pause {
            self.queue.pause = Some(Pause {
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
        for id in &self.queue.order {
            if let Some(record) = self.runs.get(id)
                && record.run.outcome.is_some()
            {
                completed_count += 1;
                completed_bytes += run_bytes(&record.run);
            }
        }
        if completed_count <= max_runs && (completed_count <= 1 || completed_bytes <= max_bytes) {
            return;
        }
        let pause_run = self.queue.pause.as_ref().map(|pause| pause.run.as_str());
        let protected_checkpoint_runs: HashSet<&str> = self
            .supervisor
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
        for id in &self.queue.order {
            if completed_count <= max_runs && (completed_count <= 1 || completed_bytes <= max_bytes)
            {
                break;
            }
            let Some(record) = self.runs.get(id) else {
                continue;
            };
            if record.run.outcome.is_none()
                || keep == Some(id.as_str())
                || pause_run == Some(id.as_str())
                || self.queue.active.as_deref() == Some(id.as_str())
                || self
                    .recovery
                    .unknown_runs
                    .iter()
                    .any(|unknown| unknown == id)
                || protected_checkpoint_runs.contains(id.as_str())
            {
                continue;
            }
            completed_count -= 1;
            completed_bytes = completed_bytes.saturating_sub(run_bytes(&record.run));
            evicted.insert(id.clone());
        }
        if evicted.is_empty() {
            return;
        }
        self.queue.order.retain(|id| !evicted.contains(id));
        for id in &evicted {
            self.runs.remove(id);
            self.queue.kept.remove(id);
        }
        self.queue
            .requests
            .retain(|_, (_, run_id)| !evicted.contains(run_id));
        self.queue
            .batch_requests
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
        let _registry = ipc::registry_lock(&self.config.root)?;
        if changed_path && ipc::lookup_live_session_id(&self.config.root, &path)?.is_some() {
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
        if !self.history.edits.records.is_empty() {
            storage::write_json(
                &history::saved_path(&path, &written_hash)?,
                &self.history.edits.records,
            )?;
        }
        let mut staged = Journal::default();
        staged.checkpoint(
            &destination_recovery,
            record,
            self.presence.drafts.keys().cloned().collect(),
        )?;
        let save_result = (|| {
            if changed_path {
                ipc::write_binding(&self.config.root, &path, &self.config.id)?;
            }
            storage::write_atomic(&path, &bytes)
        })();
        if let Err(error) = save_result {
            if changed_path {
                let _ = storage::remove(&ipc::binding(&self.config.root, &path));
                let _ = staged.clear(&destination_recovery);
            } else {
                self.recovery.journal = staged;
            }
            return Err(error.into());
        }
        self.recovery.journal = staged;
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
                let _ = storage::remove(&ipc::binding(&self.config.root, &old_path));
            }
            let old_recovery = std::mem::replace(&mut self.recovery.path, destination_recovery);
            let _ = storage::remove(&old_recovery);
        }
        if let Err(error) = self.checkpoint() {
            self.recovery.checkpoint_required = true;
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
            .pending
            .as_ref()
            .context("no notebook recovery is pending")?;
        if !restore {
            // Delete the recovery journal first so a failed discard never erases `unknown_runs`.
            self.recovery.journal.clear(&self.recovery.path)?;
            self.recovery.unknown_runs.clear();
            self.recovery.pending = None;
            return Ok(());
        }
        ensure!(
            self.file_hash == pending.base_hash
                || (pending.next_hash.is_some() && self.file_hash == pending.next_hash),
            "saved notebook changed after the recovery copy was written"
        );
        // Transfer live-editor ownership to recovered drafts before accepting another mutation.
        let mut restored = pending.clone();
        restored
            .unknown_runs
            .clone_from(&self.recovery.unknown_runs);
        restored.active = None;
        restored.next_hash = None;
        restored.base_hash.clone_from(&self.file_hash);
        self.recovery
            .journal
            .checkpoint(&self.recovery.path, restored, Vec::new())?;
        let recovery = self.recovery.pending.take().expect("recovery is pending");
        self.notebook = recovery.notebook;
        self.history.edits = recovery.edits.into();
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
        self.presence.recovered_drafts = recovery.drafts;
        for draft in &mut self.presence.recovered_drafts {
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
        self.presence.draft_generation += 1;
        self.revision += 1;
        Ok(())
    }

    fn recovery_clean(&self) -> bool {
        self.revision == self.saved
            && self.presence.drafts.is_empty()
            && self.presence.recovered_drafts.is_empty()
            && self.recovery.unknown_runs.is_empty()
            && self.queue.active.is_none()
    }

    fn checkpoint(&mut self) -> Result<()> {
        if self.recovery_clean() {
            return self.recovery.journal.clear(&self.recovery.path);
        }
        let record = self.recovery_record();
        self.recovery.journal.checkpoint(
            &self.recovery.path,
            record,
            self.presence.drafts.keys().cloned().collect(),
        )
    }

    fn persist(&mut self, entry: Entry) -> Result<()> {
        if self.recovery.checkpoint_required
            || self.recovery_clean()
            || self.recovery.journal.compact_due()
        {
            self.checkpoint()?;
            self.recovery.checkpoint_required = false;
            return Ok(());
        }
        self.recovery.journal.append(
            &self.recovery.path,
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
            edits: self.history.edits.records.iter().cloned().collect(),
            revisions: self.revisions.clone(),
            drafts: self
                .presence
                .drafts
                .values()
                .chain(&self.presence.recovered_drafts)
                .cloned()
                .collect(),
            active: self.queue.active.clone(),
            unknown_runs: self.recovery.unknown_runs.clone(),
        }
    }

    fn attach(&mut self, actor: &str, kind: ActorKind) -> std::result::Result<(), Fault> {
        use std::collections::hash_map::Entry;
        if kind == ActorKind::Cli {
            return Err(Fault::invalid("an editor kind is required"));
        }
        let Entry::Vacant(editor) = self.presence.editors.entry(actor.into()) else {
            return Err(Fault::conflict("editor is already attached"));
        };
        editor.insert(kind);
        self.presence.was_attached = true;
        self.emit("editor_attached", None, Some(actor), None);
        Ok(())
    }

    fn detach(&mut self, id: &str) -> bool {
        let Some(kind) = self.presence.editors.remove(id) else {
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
        self.presence
            .editors
            .get(id)
            .copied()
            .unwrap_or(ActorKind::Cli)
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
                .and_then(|r| r.run.outputs.len().checked_sub(1))
        } else {
            None
        };
        let legacy_actor = actor.as_ref().map(|actor| actor.id.clone());
        let actor = actor.or_else(|| {
            run.and_then(|id| {
                let record = self.runs.get(id)?;
                Some(Actor {
                    id: record.run.actor.clone(),
                    kind: record.actor_kind,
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
            let run = &self.runs.get(id)?.run;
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
        self.history.edits.push(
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
            self.history.edits.rollback();
            self.revision -= 1;
            return Err(error);
        }
        self.history.edits.prune();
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
    let python = python::resolve_python(python, cwd)?;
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
mod tests;
