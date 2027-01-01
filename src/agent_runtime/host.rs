//! Run ACP turns on the notebook host independently of an editor connection.

use super::{
    AdapterConfig, AgentRuntime, AgentThread, ControlChannel, HistoryWarning, NotebookLink,
    RecoveredReply, RunningTurn, ThreadStore, TurnContext, TurnEvent, TurnStatus, transport::Input,
};
use crate::{
    client,
    hosting::{AgentTransport, checked_reply, relay},
};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write},
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt as _},
        net::{UnixListener, UnixStream},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Condvar, Mutex, mpsc},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const EVENT_LOG_RECORD_LIMIT: usize = 64 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
pub(crate) enum AgentCall {
    List,
    ListReadOnly,
    Fork(super::ConversationFork),
    Create { title: String, agent: AdapterConfig },
    Rename { thread: String, title: String },
    Delete { thread: String },
    Read { thread: String },
    RecoverReply { reply: RecoveredReply },
    TurnLive { thread: String, turn: Uuid },
    Start(Box<Start>),
    Observe { turn: Uuid, offset: u64 },
    Control { turn: Uuid, command: Control },
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Start {
    pub(crate) turn: Uuid,
    pub(crate) agent: AdapterConfig,
    pub(crate) thread: Option<String>,
    pub(crate) prompt: String,
    pub(crate) context: TurnContext,
    pub(crate) fresh: bool,
    #[serde(default)]
    pub(crate) hold_session: bool,
}

#[derive(Deserialize, Serialize)]
pub(crate) enum Control {
    Cancel,
    Answer {
        request: String,
        option: Option<String>,
    },
}

#[derive(Deserialize, Serialize)]
enum TurnRequest {
    Observe { offset: u64 },
    Control(Control),
}

#[derive(Deserialize, Serialize)]
struct StartProcess {
    project: PathBuf,
    start: Start,
}

#[derive(Deserialize, Serialize)]
struct Event {
    next_offset: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    oob_seq: Option<u64>,
    data: TurnEvent,
}

fn socket_path(turn: Uuid) -> Result<PathBuf> {
    Ok(client::root()?.join(format!("{}.agent", turn.simple())))
}

pub(super) fn turn_socket_alive(turn: Uuid) -> bool {
    let Ok(path) = socket_path(turn) else {
        return false;
    };
    UnixStream::connect(path).is_ok()
}

#[derive(Debug)]
pub(super) struct RecoveredTurn {
    pub(super) response: String,
    pub(super) activity: Vec<String>,
    pub(super) links: Vec<NotebookLink>,
    pub(super) status: TurnStatus,
}

fn events_dir() -> Result<PathBuf> {
    let base = crate::state_dir()?;
    fs::create_dir_all(&base)?;
    let dir = base.join("agent-events");
    crate::storage::private_dir(&dir)?;
    Ok(dir)
}

fn events_path(turn: Uuid) -> Result<PathBuf> {
    Ok(events_dir()?.join(format!("{turn}.jsonl")))
}

pub(super) fn events_path_in(dir: &Path, turn: &str) -> Result<PathBuf> {
    let turn = Uuid::parse_str(turn).context("invalid agent turn ID")?;
    Ok(dir.join(format!("{turn}.jsonl")))
}

pub(super) fn done_marker_path_in(dir: &Path, turn: &str) -> Result<PathBuf> {
    let turn = Uuid::parse_str(turn).context("invalid agent turn ID")?;
    Ok(dir.join(format!("{turn}.done")))
}

fn done_marker_path_for(log_path: &Path) -> Option<PathBuf> {
    let stem = log_path.file_stem()?.to_str()?;
    let parent = log_path.parent()?;
    done_marker_path_in(parent, stem).ok()
}

#[cfg(any(test, feature = "agent-test-support"))]
pub(super) fn publish_done_marker_in(dir: &Path, turn: &str, completed_at_ms: u128) -> Result<()> {
    let done_path = done_marker_path_in(dir, turn)?;
    write_done_marker(&done_path, completed_at_ms)
}

fn write_done_marker(done_path: &Path, completed_at_ms: u128) -> Result<()> {
    let parent = done_path
        .parent()
        .context("event log done marker needs a parent directory")?;
    let parent_dir = File::open(parent)?;
    let existed = done_path.try_exists()?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    temp.write_all(completed_at_ms.to_string().as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(done_path)
        .with_context(|| format!("commit {}", done_path.display()))?;
    if let Err(sync_error) = parent_dir.sync_all() {
        if !existed {
            let _ = super::storage::remove_if_present(done_path);
        }
        return Err(sync_error.into());
    }
    Ok(())
}

pub(super) fn recover_turn_from_log(
    dir: &Path,
    turn_id: &str,
) -> io::Result<Option<RecoveredTurn>> {
    recover_turn_from_log_with_limit(dir, turn_id, EVENT_LOG_RECORD_LIMIT)
}

pub(super) fn recover_turn_from_log_with_limit(
    dir: &Path,
    turn_id: &str,
    record_limit: usize,
) -> io::Result<Option<RecoveredTurn>> {
    if dir.as_os_str().is_empty() {
        return Ok(None);
    }
    let Ok(path) = events_path_in(dir, turn_id) else {
        return Ok(None);
    };
    let file = match open_private_event_log(dir, &path) {
        Ok(file) => file,
        // ONLY ErrorKind::NotFound proves the event log is absent. ErrorKind::NotADirectory
        // and all other I/O errors must propagate so callers never treat an unreadable
        // event log as an abandoned turn.
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut response = String::new();
    let mut activity = Vec::new();
    let mut links = Vec::new();
    let mut status = None;
    let take_limit = (record_limit as u64).saturating_add(1);
    loop {
        line.clear();
        let count = reader
            .by_ref()
            .take(take_limit)
            .read_until(b'\n', &mut line)?;
        if count == 0 {
            break;
        }
        if line.len() > record_limit {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "agent event log record exceeds size limit",
            ));
        }
        if line.last() != Some(&b'\n') {
            // An incomplete trailing partial line at EOF (within the size limit)
            // indicates an in-progress or interrupted append.
            break;
        }
        let event = serde_json::from_slice::<TurnEvent>(&line).map_err(|error| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("malformed agent event log record: {error}"),
            )
        })?;
        match event {
            TurnEvent::Text(text) => response.push_str(&text),
            TurnEvent::Activity(text) => activity.push(text),
            TurnEvent::Link(link) => {
                if !links.contains(&link) {
                    links.push(link);
                }
            }
            TurnEvent::Finished(done) | TurnEvent::FinishedUnsaved { status: done, .. } => {
                status = Some(done);
                break;
            }
            _ => {}
        }
    }
    Ok(status.map(|status| RecoveredTurn {
        response,
        activity,
        links,
        status,
    }))
}

pub(super) fn log_finished_for_at_least(dir: &Path, turn_id: &str, grace: Duration) -> bool {
    if dir.as_os_str().is_empty() {
        return false;
    }
    let Ok(done_path) = done_marker_path_in(dir, turn_id) else {
        return false;
    };
    // Never treat an event log without a durable post-fsync `.done` completion proof
    // as eligible for grace expiry. Base the grace window strictly on the timestamp
    // recorded AFTER `sync_all()` + parent dir sync succeeded.
    let Ok(done_file) = open_private_event_log(dir, &done_path) else {
        return false;
    };
    let mut marker = String::new();
    if done_file.take(64).read_to_string(&mut marker).is_err() {
        return false;
    }
    let Ok(completed_ms) = marker.trim().parse::<u128>() else {
        return false;
    };
    let completed_secs = u64::try_from(completed_ms / 1000).ok();
    let completed_nanos = ((completed_ms % 1000) * 1_000_000) as u32;
    let Some(completed_at) = completed_secs
        .and_then(|secs| UNIX_EPOCH.checked_add(Duration::new(secs, completed_nanos)))
    else {
        return false;
    };
    if !SystemTime::now()
        .duration_since(completed_at)
        .is_ok_and(|age| age >= grace)
    {
        return false;
    }
    let Ok(path) = events_path_in(dir, turn_id) else {
        return false;
    };
    let Ok(file) = open_private_event_log(dir, &path) else {
        return false;
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut has_terminal = false;
    let take_limit = (EVENT_LOG_RECORD_LIMIT as u64).saturating_add(1);
    loop {
        line.clear();
        let Ok(count) = reader
            .by_ref()
            .take(take_limit)
            .read_until(b'\n', &mut line)
        else {
            return false;
        };
        if count == 0 || line.len() > EVENT_LOG_RECORD_LIMIT || line.last() != Some(&b'\n') {
            break;
        }
        let Ok(event) = serde_json::from_slice::<TurnEvent>(&line) else {
            return false;
        };
        if event.is_terminal() {
            has_terminal = true;
            break;
        }
    }
    has_terminal
}

fn open_private_event_log(dir: &Path, path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    validate_private_event_log(dir, &file)?;
    Ok(file)
}

fn validate_private_event_log(dir: &Path, file: &File) -> io::Result<()> {
    let dir_meta = fs::symlink_metadata(dir)?;
    let euid = unsafe { libc::geteuid() };
    if !(dir_meta.is_dir() && dir_meta.mode() & 0o077 == 0 && dir_meta.uid() == euid) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "Agent event log needs a private directory.",
        ));
    }
    let file_meta = file.metadata()?;
    if !(file_meta.is_file() && file_meta.mode() & 0o077 == 0 && file_meta.uid() == euid) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "Agent event log needs a private file.",
        ));
    }
    Ok(())
}

pub(crate) fn handle(project: PathBuf, request: AgentCall, output: &mut impl Write) -> Result<()> {
    let store = || ThreadStore::open(&project);
    match request {
        AgentCall::Fork(request) => {
            checked_reply(output, store().and_then(|store| store.fork(request)))
        }
        AgentCall::List => checked_reply(output, store().and_then(|store| store.list())),
        AgentCall::ListReadOnly => {
            checked_reply(output, store().and_then(|store| store.list_readonly()))
        }
        AgentCall::Create { title, agent } => checked_reply(
            output,
            store().and_then(|store| store.create(&title, agent)),
        ),
        AgentCall::Rename { thread, title } => checked_reply(
            output,
            store().and_then(|store| store.rename(&thread, &title)),
        ),
        AgentCall::Delete { thread } => {
            checked_reply(output, store().and_then(|store| store.delete(&thread)))
        }
        AgentCall::Read { thread } => {
            checked_reply(output, store().and_then(|store| store.read_latest(&thread)))
        }
        AgentCall::RecoverReply { reply } => checked_reply(
            output,
            store().and_then(|store| store.persist_recovered_reply(reply)),
        ),
        AgentCall::TurnLive { thread, turn } => checked_reply(
            output,
            store().and_then(|store| store.is_turn_live(&thread, turn)),
        ),
        AgentCall::Start(start) => checked_reply(output, start_process(project, *start)),
        AgentCall::Control { turn, command } => bridge(turn, TurnRequest::Control(command), output),
        AgentCall::Observe { turn, offset } => {
            bridge(turn, TurnRequest::Observe { offset }, output)
        }
    }
}

pub(super) fn observe_event_log_in(
    dir: &Path,
    turn: Uuid,
    offset: u64,
    output: &mut impl Write,
) -> Result<()> {
    let path = dir.join(format!("{turn}.jsonl"));
    match open_private_event_log(dir, &path) {
        Ok(file) => stream_events(file, output, offset, None)?,
        Err(error) => checked_reply::<()>(output, Err(error.into()))?,
    }
    Ok(())
}

fn bridge(turn: Uuid, request: TurnRequest, output: &mut impl Write) -> Result<()> {
    match UnixStream::connect(socket_path(turn)?) {
        Ok(mut stream) => {
            client::send(&mut stream, &request)?;
            if let Err(error) = relay(&mut stream, output)
                && error.kind() != io::ErrorKind::BrokenPipe
            {
                return Err(error.into());
            }
        }
        Err(error) => {
            if let TurnRequest::Observe { offset } = request {
                let dir = events_dir()?;
                observe_event_log_in(&dir, turn, offset, output)?;
            } else {
                checked_reply::<()>(output, Err(error).context("the agent turn already ended"))?;
            }
        }
    }
    Ok(())
}

fn start_process(project: PathBuf, start: Start) -> Result<Option<AgentThread>> {
    let packet = client::encode(&StartProcess { project, start })?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("__host_agent_turn")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // The process keeps its approved turn and tool scope active after all
    // notebook clients disconnect.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().context("start agent worker on the host")?;
    let sent = child.stdin.take().expect("piped input").write_all(&packet);
    let mut output = BufReader::new(child.stdout.take().expect("piped output"));
    let reply = sent
        .map_err(anyhow::Error::from)
        .and_then(|_| crate::hosting::receive_reply(&mut output));
    if reply.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    reply
}

struct SocketGuard(PathBuf);

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

struct Spool {
    path: Option<PathBuf>,
    state: Mutex<SpoolState>,
    change: Condvar,
}

struct SpoolState {
    file: File,
    end: u64,
    finished: bool,
    oob_mode: bool,
    oob: Vec<TurnEvent>,
    active_observers: usize,
    oob_drained: usize,
}

struct ObserverGuard<'a>(&'a Spool);

impl<'a> ObserverGuard<'a> {
    fn register(spool: &'a Spool) -> Self {
        let mut state = spool.state.lock().expect("agent event state");
        state.active_observers += 1;
        spool.change.notify_all();
        Self(spool)
    }
}

impl Drop for ObserverGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().expect("agent event state");
        state.active_observers = state.active_observers.saturating_sub(1);
        self.0.change.notify_all();
    }
}

impl Spool {
    fn new(file: File, path: Option<PathBuf>) -> Self {
        Self {
            path,
            state: Mutex::new(SpoolState {
                file,
                end: 0,
                finished: false,
                oob_mode: false,
                oob: Vec::new(),
                active_observers: 0,
                oob_drained: 0,
            }),
            change: Condvar::new(),
        }
    }

    fn publish_post_fsync_marker(&self) {
        let Some(log_path) = self.path.as_deref() else {
            return;
        };
        if let Some(parent) = log_path.parent()
            && let Err(error) = File::open(parent).and_then(|dir| dir.sync_all())
        {
            eprintln!("Turbobook agent event log dir sync: {error}");
            return;
        }
        if let Some(done_path) = done_marker_path_for(log_path) {
            let completed_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            if let Err(error) = write_done_marker(&done_path, completed_ms) {
                eprintln!("Turbobook agent event log done marker: {error:#}");
            }
        }
    }

    fn append(&self, event: TurnEvent) -> Result<()> {
        let bytes = client::encode(&event)?;
        let terminal = event.is_terminal();
        let mut state = self.state.lock().expect("agent event state");
        if state.finished {
            return Ok(());
        }
        if state.oob_mode {
            state.oob.push(event);
            if terminal {
                state.finished = true;
            }
            self.change.notify_all();
            return Ok(());
        }
        let base = state.end;
        if let Err(error) = state.file.write_all(&bytes).and_then(|()| {
            if terminal {
                state.file.sync_all()
            } else {
                Ok(())
            }
        }) {
            let _ = state.file.set_len(base);
            let _ = state.file.seek(SeekFrom::Start(base));
            // Switch to out-of-band delivery so active observers still receive
            // every unpersisted chunk instead of silently losing the reply.
            state.oob_mode = true;
            state.oob.push(event);
            if terminal {
                state.finished = true;
            }
            self.change.notify_all();
            return Err(error.into());
        }
        state.end += bytes.len() as u64;
        state.finished = terminal;
        if terminal {
            self.publish_post_fsync_marker();
        }
        self.change.notify_all();
        Ok(())
    }

    /// Fsync the durable terminal `Finished` event BEFORE writing or announcing
    /// `RecoveredReply` or publishing the post-fsync `.done` grace timestamp, so
    /// observers never receive a recovery confirmation before the terminal record
    /// is durable on disk and grace cleanup never begins before `sync_all()`.
    fn append_terminal(&self, status: TurnStatus, emit_recovered_warning: bool) -> Result<()> {
        let finished_bytes = client::encode(&TurnEvent::Finished(status))?;
        let recovered_bytes = emit_recovered_warning
            .then(|| client::encode(&TurnEvent::HistoryWarning(HistoryWarning::RecoveredReply)))
            .transpose()?;
        let mut state = self.state.lock().expect("agent event state");
        if state.finished {
            return Ok(());
        }
        if state.oob_mode {
            bail!("agent event log already switched to out-of-band delivery");
        }
        let base = state.end;
        if let Err(error) = state
            .file
            .write_all(&finished_bytes)
            .and_then(|()| state.file.sync_all())
        {
            let _ = state.file.set_len(base);
            let _ = state.file.seek(SeekFrom::Start(base));
            return Err(error.into());
        }
        let after_finished = base + finished_bytes.len() as u64;
        let mut final_end = after_finished;
        if let Some(warning_bytes) = recovered_bytes {
            match state
                .file
                .write_all(&warning_bytes)
                .and_then(|()| state.file.sync_all())
            {
                Ok(()) => final_end += warning_bytes.len() as u64,
                Err(error) => {
                    // Finished is already durable on disk; roll back only the partial
                    // trailing warning, publish the post-fsync marker, and still expose
                    // the durable Finished event.
                    let _ = state.file.set_len(after_finished);
                    let _ = state.file.seek(SeekFrom::Start(after_finished));
                    let _ = state.file.sync_all();
                    self.publish_post_fsync_marker();
                    state.end = after_finished;
                    state.finished = true;
                    self.change.notify_all();
                    return Err(error.into());
                }
            }
        }
        self.publish_post_fsync_marker();
        state.end = final_end;
        state.finished = true;
        self.change.notify_all();
        Ok(())
    }

    /// Deliver terminal save-failure/unsaved-reply events directly over the active
    /// observer stream when durable event-log persistence fails. When the reply
    /// is unsaved, emit a single atomic terminal-unsaved event carrying BOTH the
    /// warning and the authoritative final status so a drop cannot split them.
    fn fail_terminal_oob(&self, status: TurnStatus, unsaved_reply: bool) {
        let mut state = self.state.lock().expect("agent event state");
        if state.finished {
            return;
        }
        state.oob_mode = true;
        if unsaved_reply {
            state.oob.push(TurnEvent::FinishedUnsaved {
                status,
                warning: HistoryWarning::SaveReply,
            });
        } else {
            state.oob.push(TurnEvent::Finished(status));
        }
        state.finished = true;
        self.change.notify_all();
    }

    fn wait_for_oob_delivery(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().expect("agent event state");
        // Stay alive up to the bounded timeout both when no observer has
        // connected yet (`oob_drained == 0`) AND while any registered observer
        // is still draining (`active_observers > 0`).
        while state.active_observers > 0 || state.oob_drained == 0 {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (next, _) = self
                .change
                .wait_timeout(state, remaining)
                .expect("agent event state");
            state = next;
        }
    }

    fn mark_oob_drained(&self) {
        let mut state = self.state.lock().expect("agent event state");
        state.oob_drained += 1;
        self.change.notify_all();
    }

    fn finish(&self) {
        let mut state = self.state.lock().expect("agent event state");
        state.finished = true;
        self.change.notify_all();
    }

    fn tail(&self, offset: u64, oob_index: usize) -> (u64, Vec<TurnEvent>, bool) {
        let state = self.state.lock().expect("agent event state");
        let state = self
            .change
            .wait_while(state, |state| {
                state.end <= offset && state.oob.len() <= oob_index && !state.finished
            })
            .expect("agent event state");
        let oob = if oob_index < state.oob.len() {
            state.oob[oob_index..].to_vec()
        } else {
            Vec::new()
        };
        (state.end, oob, state.finished)
    }
}

/// RAII cleanup guard installed immediately after local worker spawn so ANY
/// subsequent error (including broken pipe on the startup ack) cancels, joins,
/// and kills the worker process group.
struct RunningTurnGuard {
    turn: Option<RunningTurn>,
    completed_normally: bool,
    shutdown_timeout: Duration,
}

impl RunningTurnGuard {
    fn new(turn: RunningTurn, shutdown_timeout: Duration) -> Self {
        Self {
            turn: Some(turn),
            completed_normally: false,
            shutdown_timeout,
        }
    }

    fn turn(&self) -> &RunningTurn {
        self.turn.as_ref().expect("running turn active")
    }

    fn mark_completed(&mut self) {
        self.completed_normally = true;
    }
}

impl Drop for RunningTurnGuard {
    fn drop(&mut self) {
        if let Some(mut turn) = self.turn.take() {
            if self.completed_normally {
                turn.join_within(self.shutdown_timeout);
            } else {
                turn.shutdown_and_join(self.shutdown_timeout);
            }
        }
    }
}

pub(crate) fn run_process() -> Result<()> {
    let packet = client::receive::<StartProcess>(&mut io::stdin().lock())?
        .context("missing host agent turn")?;
    let turn = packet.start.turn;
    let mut ready = io::stdout();
    let prepared = match prepare_turn(packet) {
        Ok(outcome) => outcome,
        Err(error) => {
            checked_reply::<()>(&mut ready, Err(error))?;
            return Ok(());
        }
    };
    run_prepared(turn, prepared, &mut ready)
}

fn run_prepared(turn: Uuid, prepared: Prepared, ready: &mut impl Write) -> Result<()> {
    // Declare `_runtime` before `running` so that on ANY early return (including
    // startup ack BrokenPipe), `running`'s Drop tears down and joins the worker
    // BEFORE `_runtime` drops.
    let (_runtime, mut running, listener, _guard, log, path) = prepared;
    checked_reply(ready, Ok(running.turn().created_thread.clone()))?;
    let spool = Arc::new(Spool::new(log, Some(path.clone())));
    let control = running.turn().local_control();
    let state = spool.clone();
    let control_thread = thread::spawn(move || -> Result<()> {
        for stream in listener.incoming() {
            let stream = stream?;
            let control = control.clone();
            let state = state.clone();
            let path = path.clone();
            thread::spawn(move || {
                let _ = handle_control(stream, turn, control, &state, &path);
            });
        }
        Ok(())
    });
    let mut save_warning = false;
    let mut oob_terminal_error = None;
    let result = (|| -> Result<()> {
        loop {
            let event = match running.turn().events.recv_blocking() {
                Ok(event) => event,
                Err(_) => bail!("the agent closed before finishing"),
            };
            if matches!(event, TurnEvent::HistoryWarning(HistoryWarning::SaveReply)) {
                save_warning = true;
                continue;
            }
            if let TurnEvent::Finished(status) = event {
                if let Err(error) = spool.append_terminal(status.clone(), save_warning) {
                    eprintln!("Turbobook agent event log terminal write failed: {error:#}");
                    spool.fail_terminal_oob(status, save_warning);
                    spool.wait_for_oob_delivery(Duration::from_secs(3));
                    oob_terminal_error = Some(error);
                }
                break;
            }
            if let Err(error) = spool.append(event) {
                eprintln!(
                    "Turbobook agent event log write failed (delivering out-of-band): {error:#}"
                );
            }
        }
        Ok(())
    })();
    spool.finish();
    if result.is_ok() {
        running.mark_completed();
    }
    // The process can exit as soon as all events are durable/delivered and the worker stops.
    drop(running);
    drop(_runtime);
    drop(control_thread);
    match (result, oob_terminal_error) {
        (Err(err), _) => Err(err),
        (Ok(()), Some(err)) => Err(err),
        (Ok(()), None) => Ok(()),
    }
}

type Prepared = (
    AgentRuntime,
    RunningTurnGuard,
    UnixListener,
    SocketGuard,
    File,
    PathBuf,
);

struct FileCleanup(Option<PathBuf>);

impl FileCleanup {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for FileCleanup {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = super::storage::remove_if_present(&path);
        }
    }
}

fn prepare_turn(packet: StartProcess) -> Result<Prepared> {
    let turn = packet.start.turn;
    let store = ThreadStore::open(&packet.project)?;
    let runtime = AgentRuntime::new(store, std::env::current_exe()?);
    let socket = socket_path(turn)?;
    let listener = UnixListener::bind(&socket)?;
    let guard = SocketGuard(socket);
    let path = events_path(turn)?;
    let log = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    let mut log_cleanup = FileCleanup(Some(path.clone()));
    let handle = runtime.start_local(packet.start)?;
    let running = RunningTurnGuard::new(handle, Duration::from_secs(3));
    log_cleanup.disarm();
    Ok((runtime, running, listener, guard, log, path))
}

fn handle_control(
    mut stream: UnixStream,
    turn: Uuid,
    control: mpsc::Sender<Input>,
    spool: &Spool,
    path: &Path,
) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let Some(request) = client::receive(&mut BufReader::new(&mut stream))? else {
        return Ok(());
    };
    match request {
        TurnRequest::Observe { offset } => {
            let dir = path
                .parent()
                .context("agent event log path missing parent directory")?;
            match open_private_event_log(dir, path) {
                Ok(file) => stream_events(file, &mut stream, offset, Some(spool)),
                Err(error) => checked_reply::<()>(&mut stream, Err(error.into())),
            }
        }
        TurnRequest::Control(command) => {
            let (input, answered) = match command {
                Control::Cancel => (Input::Cancel(turn.to_string()), None),
                Control::Answer { request, option } => (
                    Input::Answer {
                        turn: turn.to_string(),
                        request: request.clone(),
                        option,
                    },
                    Some(request),
                ),
            };
            let result = control
                .send(input)
                .map_err(|_| anyhow!("the agent turn already ended"));
            if result.is_ok()
                && let Some(request) = answered
            {
                spool.append(TurnEvent::PermissionClosed(request))?;
            }
            checked_reply(&mut stream, result)
        }
    }
}

#[cfg(test)]
pub(super) fn observe_via_handle_control_for_test(
    turn: Uuid,
    path: &Path,
    offset: u64,
) -> Result<Vec<u8>> {
    let (mut client_stream, server_stream) = UnixStream::pair()?;
    let spool_file = tempfile::tempfile()?;
    let spool = Spool::new(spool_file, None);
    spool.finish();
    let (tx, _rx) = mpsc::channel();
    let path_owned = path.to_path_buf();
    let server =
        thread::spawn(move || handle_control(server_stream, turn, tx, &spool, &path_owned));
    client::send(&mut client_stream, &TurnRequest::Observe { offset })?;
    let mut bytes = Vec::new();
    client_stream.read_to_end(&mut bytes)?;
    server
        .join()
        .map_err(|_| anyhow!("handle_control test thread panicked"))??;
    Ok(bytes)
}

fn stream_events(
    mut file: File,
    output: &mut impl Write,
    mut offset: u64,
    spool: Option<&Spool>,
) -> Result<()> {
    if offset > file.metadata()?.len() {
        return checked_reply::<()>(output, Err(anyhow!("unknown agent event cursor")));
    }
    let _observer = spool.map(ObserverGuard::register);
    file.seek(SeekFrom::Start(offset))?;
    checked_reply(output, Ok(()))?;
    let mut file = BufReader::new(file);
    let mut oob_index = 0usize;
    loop {
        let (end, oob_batch, finished) = match spool {
            Some(spool) => {
                let (end, oob_batch, finished) = spool.tail(offset, oob_index);
                if offset >= end && oob_batch.is_empty() && finished {
                    break;
                }
                (end, oob_batch, finished)
            }
            None => (file.get_ref().metadata()?.len(), Vec::new(), true),
        };
        use std::io::{BufRead, Read};
        let mut line = Vec::new();
        while offset < end {
            let line_start = offset;
            let count = file
                .by_ref()
                .take((end - offset).min(64 * 1024 * 1024))
                .read_until(b'\n', &mut line)?;
            if count == 0 || line.last() != Some(&b'\n') {
                return Ok(());
            }
            offset += count as u64;
            let event: TurnEvent = serde_json::from_slice(&line)?;
            if event.is_terminal() {
                // Finished is fsynced before any trailing RecoveredReply marker on disk.
                // Deliver RecoveredReply first (keeping cursor at line_start until Finished
                // is delivered) so observers receive the warning before stopping on Finished.
                if offset < end {
                    let mut trailing = Vec::new();
                    let extra = file
                        .by_ref()
                        .take((end - offset).min(64 * 1024 * 1024))
                        .read_until(b'\n', &mut trailing)?;
                    if extra > 0
                        && trailing.last() == Some(&b'\n')
                        && let Ok(
                            warning @ TurnEvent::HistoryWarning(HistoryWarning::RecoveredReply),
                        ) = serde_json::from_slice::<TurnEvent>(&trailing)
                    {
                        client::send(
                            output,
                            &Event {
                                next_offset: line_start,
                                oob_seq: None,
                                data: warning,
                            },
                        )?;
                        output.flush()?;
                        offset += extra as u64;
                    }
                }
                client::send(
                    output,
                    &Event {
                        next_offset: offset,
                        oob_seq: None,
                        data: event,
                    },
                )?;
                output.flush()?;
                return Ok(());
            }
            client::send(
                output,
                &Event {
                    next_offset: offset,
                    oob_seq: None,
                    data: event,
                },
            )?;
            output.flush()?;
            line.clear();
        }
        if !oob_batch.is_empty() {
            let mut saw_terminal = false;
            for event in oob_batch {
                let seq = oob_index as u64;
                oob_index += 1;
                saw_terminal |= event.is_terminal();
                client::send(
                    output,
                    &Event {
                        next_offset: offset,
                        oob_seq: Some(seq),
                        data: event,
                    },
                )?;
                output.flush()?;
                if saw_terminal {
                    if let Some(spool) = spool {
                        spool.mark_oob_drained();
                    }
                    return Ok(());
                }
            }
            if finished && let Some(spool) = spool {
                spool.mark_oob_drained();
            }
        }
        if spool.is_none() {
            break;
        }
    }
    Ok(())
}

pub(super) fn attach(
    transport: Arc<AgentTransport>,
    project: PathBuf,
    turn: Uuid,
    created_thread: Option<AgentThread>,
) -> Result<RunningTurn> {
    let (events, receiver) = async_channel::bounded(256);
    let (control, requests) =
        mpsc::channel::<(Control, Option<async_channel::Sender<Result<()>>>)>();
    let control_transport = transport.clone();
    let root = project.clone();
    let control_events = events.clone();
    thread::Builder::new()
        .name("host-agent-control".into())
        .spawn(move || {
            for (command, reply) in requests {
                let outcome =
                    control_transport.call::<()>(&root, AgentCall::Control { turn, command });
                if let Err(error) = &outcome {
                    eprintln!("Turbobook host agent control: {error:#}");
                    if reply.is_none() {
                        let _ = control_events.send_blocking(TurnEvent::ControlFailed(
                            "The notebook host did not accept the agent decision. Reconnect to check its status.".into(),
                        ));
                    }
                }
                if let Some(reply) = reply {
                    let _ = reply.send_blocking(outcome);
                }
            }
        })?;
    thread::Builder::new()
        .name("host-agent-events".into())
        .spawn(move || {
            let mut offset = 0;
            let mut interruptions = 0;
            let mut delivered_warning_at_offset = false;
            let mut next_oob_seq = 0u64;
            while interruptions < 3 && !events.is_closed() {
                let stream = transport.stream(&project, AgentCall::Observe { turn, offset });
                match stream {
                    Ok(mut stream) => {
                        let mut saw_same_offset_warning_in_conn = false;
                        let mut last_conn_oob_seq: Option<u64> = None;
                        loop {
                            let event = client::receive::<Event>(&mut stream);
                            let Ok(Some(event)) = event else {
                                break;
                            };
                            if let Some(seq) = event.oob_seq {
                                if event.next_offset < offset
                                    || last_conn_oob_seq.is_some_and(|prev| seq <= prev)
                                {
                                    break;
                                }
                                last_conn_oob_seq = Some(seq);
                                if seq < next_oob_seq {
                                    continue;
                                }
                                next_oob_seq = seq + 1;
                                let finished = event.data.is_terminal();
                                if events.send_blocking(event.data).is_err() || finished {
                                    return;
                                }
                                interruptions = 0;
                                continue;
                            }
                            let is_recovered_warning = matches!(
                                event.data,
                                TurnEvent::HistoryWarning(HistoryWarning::RecoveredReply)
                            );
                            if event.next_offset < offset
                                || (event.next_offset == offset
                                    && (!is_recovered_warning || saw_same_offset_warning_in_conn))
                            {
                                break;
                            }
                            if event.next_offset == offset {
                                // At most one same-offset recovery warning per connection;
                                // suppress cross-reconnect duplicates while continuing to
                                // read the terminal Finished event. Do NOT reset `interruptions`
                                // until the cursor actually advances so a server repeatedly
                                // failing on the same warning cannot spin forever.
                                saw_same_offset_warning_in_conn = true;
                                if delivered_warning_at_offset {
                                    continue;
                                }
                                delivered_warning_at_offset = true;
                                if events.send_blocking(event.data).is_err() {
                                    return;
                                }
                                continue;
                            }
                            let finished = event.data.is_terminal();
                            offset = event.next_offset;
                            delivered_warning_at_offset = false;
                            saw_same_offset_warning_in_conn = false;
                            if events.send_blocking(event.data).is_err() || finished {
                                return;
                            }
                            interruptions = 0;
                        }
                    }
                    Err(error) => eprintln!("Turbobook host agent events: {error:#}"),
                }
                interruptions += 1;
                thread::sleep(Duration::from_millis(250));
            }
            let _ = events.send_blocking(TurnEvent::Disconnected(
                "The agent event stream closed. Reopen or reconnect to check its status.".into(),
            ));
        })?;
    Ok(RunningTurn {
        id: turn.to_string(),
        events: receiver,
        created_thread,
        control: ControlChannel::Hosted(control),
        cancel_on_drop: false,
        worker: None,
    })
}

#[test]
fn reconnect_retains_provider_step_and_elapsed_origin() -> Result<()> {
    use super::ProviderPhase;
    use std::time::SystemTime;

    let log = tempfile::NamedTempFile::new()?;
    let spool = Spool::new(log.reopen()?, None);
    let started = SystemTime::now() - Duration::from_secs(137);
    let observe = |offset| -> Result<Event> {
        let mut bytes = Vec::new();
        stream_events(log.reopen()?, &mut bytes, offset, None)?;
        let mut reader = bytes.as_slice();
        crate::hosting::receive_reply::<()>(&mut reader)?;
        client::receive(&mut reader)?.context("missing provider status")
    };
    spool.append(TurnEvent::Provider {
        started,
        phase: ProviderPhase::Preparing { step: 1 },
    })?;
    let cursor = observe(0)?.next_offset;
    spool.append(TurnEvent::Provider {
        started,
        phase: ProviderPhase::Preparing { step: 2 },
    })?;
    let TurnEvent::Provider {
        started: origin,
        phase,
    } = observe(cursor)?.data
    else {
        bail!("expected provider status on reconnect")
    };
    assert_eq!(origin, started);
    assert_eq!(phase, ProviderPhase::Preparing { step: 2 });
    Ok(())
}

#[test]
fn file_cleanup_removes_unarmed_log_and_keeps_disarmed_log() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let orphan = dir.path().join("orphan.jsonl");
    fs::write(&orphan, b"")?;
    {
        let _guard = FileCleanup(Some(orphan.clone()));
    }
    assert!(!orphan.exists());

    let kept = dir.path().join("kept.jsonl");
    fs::write(&kept, b"ok")?;
    {
        let mut guard = FileCleanup(Some(kept.clone()));
        guard.disarm();
    }
    assert!(kept.exists());
    Ok(())
}

#[test]
fn spool_append_terminal_fsyncs_finished_before_recovered_reply_and_streams_both() -> Result<()> {
    let log = tempfile::NamedTempFile::new()?;
    let spool = Spool::new(log.reopen()?, Some(log.path().to_path_buf()));
    spool.append(TurnEvent::Text("saved text".into()))?;
    spool.append_terminal(TurnStatus::Complete, true)?;

    // Verify on disk that Finished is written BEFORE RecoveredReply.
    let raw = fs::read_to_string(log.path())?;
    let lines: Vec<&str> = raw.lines().collect();
    assert_eq!(lines.len(), 3);
    assert!(matches!(
        serde_json::from_str::<TurnEvent>(lines[1])?,
        TurnEvent::Finished(TurnStatus::Complete)
    ));
    assert!(matches!(
        serde_json::from_str::<TurnEvent>(lines[2])?,
        TurnEvent::HistoryWarning(HistoryWarning::RecoveredReply)
    ));

    // Verify stream_events delivers RecoveredReply before Finished, keeping
    // the cursor at the Finished line until Finished itself is emitted.
    let mut bytes = Vec::new();
    stream_events(log.reopen()?, &mut bytes, 0, None)?;
    let mut reader = bytes.as_slice();
    crate::hosting::receive_reply::<()>(&mut reader)?;
    let ev1: Event = client::receive(&mut reader)?.context("missing text")?;
    let ev2: Event = client::receive(&mut reader)?.context("missing warning")?;
    let ev3: Event = client::receive(&mut reader)?.context("missing finished")?;
    assert!(matches!(ev1.data, TurnEvent::Text(ref t) if t == "saved text"));
    assert!(matches!(
        ev2.data,
        TurnEvent::HistoryWarning(HistoryWarning::RecoveredReply)
    ));
    assert_eq!(ev2.next_offset, ev1.next_offset);
    assert!(matches!(
        ev3.data,
        TurnEvent::Finished(TurnStatus::Complete)
    ));
    assert!(ev3.next_offset > ev2.next_offset);

    // Verify append_terminal on an unwritable fd never announces RecoveredReply.
    let ro = tempfile::NamedTempFile::new()?;
    let readonly_file = File::open(ro.path())?;
    let bad_spool = Spool::new(readonly_file, Some(ro.path().to_path_buf()));
    assert!(
        bad_spool
            .append_terminal(TurnStatus::Complete, true)
            .is_err()
    );
    assert_eq!(fs::read(ro.path())?.len(), 0);
    Ok(())
}

#[test]
fn host_attach_emits_disconnected_event_instead_of_failed_terminal_event() -> Result<()> {
    let transport = Arc::new(AgentTransport::Local(PathBuf::from("/usr/bin/false")));
    let running = attach(transport, PathBuf::from("/tmp"), Uuid::new_v4(), None)?;
    let event = running.events.recv_blocking()?;
    assert!(
        matches!(event, TurnEvent::Disconnected(_)),
        "expected TurnEvent::Disconnected, got {event:?}"
    );
    Ok(())
}

#[test]
fn terminal_event_log_failure_delivers_unsaved_reply_out_of_band_to_active_observer() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let events_dir = dir.path().join("agent-events");
    crate::storage::private_dir(&events_dir)?;
    let turn = Uuid::new_v4();
    let log_path = events_path_in(&events_dir, &turn.to_string())?;
    let init = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&log_path)?;
    drop(init);
    // Open read-only so both append() and append_terminal() fail disk persistence.
    let readonly = File::open(&log_path)?;
    let spool = Arc::new(Spool::new(readonly, Some(log_path.clone())));

    let (mut client_stream, server_stream) = UnixStream::pair()?;
    let spool_for_observer = spool.clone();
    let path_for_observer = log_path.clone();
    let (tx, _rx) = mpsc::channel();
    let observer = thread::spawn(move || {
        handle_control(
            server_stream,
            turn,
            tx,
            &spool_for_observer,
            &path_for_observer,
        )
    });
    client::send(&mut client_stream, &TurnRequest::Observe { offset: 0 })?;

    // Wait briefly for the active observer to register on the spool.
    let deadline = Instant::now() + Duration::from_secs(2);
    while spool.state.lock().unwrap().active_observers == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(spool.state.lock().unwrap().active_observers, 1);

    // Event-log writes fail, switching to OOB and delivering Text + atomic FinishedUnsaved.
    assert!(
        spool
            .append(TurnEvent::Text("completed unsaved reply".into()))
            .is_err()
    );
    assert!(spool.append_terminal(TurnStatus::Complete, true).is_err());
    spool.fail_terminal_oob(TurnStatus::Complete, true);
    spool.wait_for_oob_delivery(Duration::from_secs(2));
    spool.finish();

    let mut reader = BufReader::new(client_stream);
    crate::hosting::receive_reply::<()>(&mut reader)?;
    let ev1: Event = client::receive(&mut reader)?.context("missing OOB text")?;
    let ev2: Event = client::receive(&mut reader)?.context("missing OOB FinishedUnsaved")?;
    assert!(
        client::receive::<Event>(&mut reader)?.is_none(),
        "atomic FinishedUnsaved must be the final event with no split warning/finished frame"
    );
    assert_eq!(ev1.oob_seq, Some(0));
    assert!(matches!(ev1.data, TurnEvent::Text(ref t) if t == "completed unsaved reply"));
    assert_eq!(ev2.oob_seq, Some(1));
    assert!(matches!(
        ev2.data,
        TurnEvent::FinishedUnsaved {
            status: TurnStatus::Complete,
            warning: HistoryWarning::SaveReply,
        }
    ));

    observer
        .join()
        .map_err(|_| anyhow!("observer thread panicked"))??;
    assert!(!done_marker_path_in(&events_dir, &turn.to_string())?.exists());
    Ok(())
}

#[test]
fn reconnect_deduplicates_repeated_recovery_warning_and_reads_terminal_event() -> Result<()> {
    let mut ok_header = Vec::new();
    checked_reply(&mut ok_header, Ok(()))?;
    let ok_line = String::from_utf8(ok_header)?;

    let dir = tempfile::tempdir()?;
    let state_file = dir.path().join("attempts.txt");
    let helper = dir.path().join("fake-helper");
    fs::write(
        &helper,
        format!(
            r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path

state = Path({:?})
attempt = int(state.read_text()) if state.exists() else 0
state.write_text(str(attempt + 1))

raw = sys.stdin.readline()
sys.stdout.write({:?})
if attempt == 0:
    # First connection sends text + same-offset RecoveredReply, then drops before Finished.
    sys.stdout.write(json.dumps({{"next_offset": 20, "data": {{"Text": "saved"}}}}) + "\n")
    sys.stdout.write(json.dumps({{"next_offset": 20, "data": {{"HistoryWarning": "RecoveredReply"}}}}) + "\n")
    sys.stdout.flush()
    sys.exit(0)
else:
    # Second connection resumes at offset 20, repeats RecoveredReply, then sends Finished.
    sys.stdout.write(json.dumps({{"next_offset": 20, "data": {{"HistoryWarning": "RecoveredReply"}}}}) + "\n")
    sys.stdout.write(json.dumps({{"next_offset": 60, "data": {{"Finished": "Complete"}}}}) + "\n")
    sys.stdout.flush()
    sys.exit(0)
"#,
            state_file.display().to_string(),
            ok_line
        ),
    )?;
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))?;

    let transport = Arc::new(AgentTransport::Local(helper));
    let running = attach(transport, dir.path().to_path_buf(), Uuid::new_v4(), None)?;
    let mut received = Vec::new();
    while let Ok(ev) = running.events.recv_blocking() {
        let done = matches!(ev, TurnEvent::Finished(_) | TurnEvent::Disconnected(_));
        received.push(ev);
        if done {
            break;
        }
    }
    assert_eq!(
        received.len(),
        3,
        "expected deduplicated [Text, RecoveredReply, Finished], got {received:?}"
    );
    assert!(matches!(received[0], TurnEvent::Text(ref t) if t == "saved"));
    assert!(matches!(
        received[1],
        TurnEvent::HistoryWarning(HistoryWarning::RecoveredReply)
    ));
    assert!(matches!(
        received[2],
        TurnEvent::Finished(TurnStatus::Complete)
    ));

    // Also verify two same-offset RecoveredReply events on the SAME connection are rejected.
    let bad_helper = dir.path().join("bad-helper");
    fs::write(
        &bad_helper,
        format!(
            r#"#!/usr/bin/env python3
import json, sys
_ = sys.stdin.readline()
sys.stdout.write({:?})
sys.stdout.write(json.dumps({{"next_offset": 0, "data": {{"HistoryWarning": "RecoveredReply"}}}}) + "\n")
sys.stdout.write(json.dumps({{"next_offset": 0, "data": {{"HistoryWarning": "RecoveredReply"}}}}) + "\n")
sys.stdout.write(json.dumps({{"next_offset": 40, "data": {{"Finished": "Complete"}}}}) + "\n")
sys.stdout.flush()
"#,
            ok_line
        ),
    )?;
    fs::set_permissions(&bad_helper, fs::Permissions::from_mode(0o700))?;
    let bad_running = attach(
        Arc::new(AgentTransport::Local(bad_helper)),
        dir.path().to_path_buf(),
        Uuid::new_v4(),
        None,
    )?;
    let mut bad_events = Vec::new();
    while let Ok(ev) = bad_running.events.recv_blocking() {
        let done = matches!(ev, TurnEvent::Finished(_) | TurnEvent::Disconnected(_));
        bad_events.push(ev);
        if done {
            break;
        }
    }
    assert!(
        matches!(bad_events.last(), Some(TurnEvent::Disconnected(_))),
        "same-connection duplicate recovery warning must be rejected, got {bad_events:?}"
    );
    Ok(())
}

#[test]
fn startup_ack_broken_pipe_tears_down_worker_process_group() -> Result<()> {
    struct BrokenPipeWriter;
    impl Write for BrokenPipeWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(
                ErrorKind::BrokenPipe,
                "startup ack broken pipe",
            ))
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(
                ErrorKind::BrokenPipe,
                "startup ack broken pipe",
            ))
        }
    }

    let dir = tempfile::tempdir()?;
    let project = dir.path().join("project");
    fs::create_dir(&project)?;
    let state_dir = dir.path().join("state");
    let store = ThreadStore::at(&project, &state_dir)?;
    let runtime = AgentRuntime::new(store, PathBuf::from("/usr/bin/true"));

    let exe = dir.path().join("claude");
    let pid_file = dir.path().join("pids.json");
    fs::write(
        &exe,
        format!(
            r#"#!/usr/bin/env python3
import json, os, subprocess, time
from pathlib import Path
sub = subprocess.Popen(["sleep", "60"])
target = Path({:?})
tmp = target.with_suffix(".tmp")
tmp.write_text(json.dumps({{"parent": os.getpid(), "child": sub.pid}}))
os.replace(tmp, target)
time.sleep(60)
"#,
            pid_file.display().to_string()
        ),
    )?;
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700))?;

    let turn = Uuid::new_v4();
    let sock_path = dir.path().join(format!("{}.agent", turn.simple()));
    let listener = UnixListener::bind(&sock_path)?;
    let guard = SocketGuard(sock_path);
    let log_path = dir.path().join(format!("{turn}.jsonl"));
    let log = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&log_path)?;
    let handle = runtime.start_local(Start {
        turn,
        agent: AdapterConfig {
            cli: Some(super::CliAgent::Claude),
            executable: exe,
            arguments: vec![],
        },
        thread: None,
        prompt: "hang forever".into(),
        context: TurnContext {
            policy: Some(crate::guided::Policy::default()),
            session: Some("sess-startup-ack".into()),
            ..TurnContext::default()
        },
        fresh: false,
        hold_session: false,
    })?;
    let running = RunningTurnGuard::new(handle, Duration::from_secs(3));

    // Wait for the spawned worker CLI and its detached grandchild to record their PIDs
    // before failing the startup ack write with BrokenPipe.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !pid_file.try_exists()? {
        anyhow::ensure!(Instant::now() < deadline, "CLI worker did not start");
        thread::sleep(Duration::from_millis(15));
    }
    let pids: serde_json::Value = serde_json::from_str(&fs::read_to_string(&pid_file)?)?;
    let parent_pid = pids["parent"].as_i64().unwrap() as i32;
    let child_pid = pids["child"].as_i64().unwrap() as i32;

    let mut broken = BrokenPipeWriter;
    let err = run_prepared(
        turn,
        (runtime, running, listener, guard, log, log_path),
        &mut broken,
    )
    .unwrap_err();
    assert!(
        err.chain().any(|cause| {
            cause
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == ErrorKind::BrokenPipe)
        }),
        "expected BrokenPipe error, got {err:#}"
    );

    let dead = |pid: i32| unsafe { libc::kill(pid, 0) == -1 };
    let wait_dead = Instant::now() + Duration::from_secs(2);
    while (!dead(parent_pid) || !dead(child_pid)) && Instant::now() < wait_dead {
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        dead(parent_pid),
        "parent CLI process leaked after startup ack failure"
    );
    assert!(
        dead(child_pid),
        "grandchild process leaked after startup ack failure"
    );
    Ok(())
}

#[test]
fn fast_host_waits_for_first_observer_and_delivers_unsaved_oob_reply() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let events_dir = dir.path().join("agent-events");
    crate::storage::private_dir(&events_dir)?;
    let turn = Uuid::new_v4();
    let log_path = events_path_in(&events_dir, &turn.to_string())?;
    drop(
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&log_path)?,
    );
    // Open read-only so all event-log writes fail and switch to OOB delivery.
    let readonly = File::open(&log_path)?;
    let spool = Arc::new(Spool::new(readonly, Some(log_path.clone())));

    // Host completes with all saves failing BEFORE ANY observer connects (active_observers == 0).
    assert_eq!(spool.state.lock().unwrap().active_observers, 0);
    assert!(
        spool
            .append(TurnEvent::Text("fast unsaved reply".into()))
            .is_err()
    );
    assert!(spool.append_terminal(TurnStatus::Complete, true).is_err());
    spool.fail_terminal_oob(TurnStatus::Complete, true);

    let spool_for_host = spool.clone();
    let host_waiter = thread::spawn(move || {
        spool_for_host.wait_for_oob_delivery(Duration::from_secs(3));
        spool_for_host.finish();
    });

    // Wait briefly to prove the host did NOT exit immediately while active_observers == 0.
    thread::sleep(Duration::from_millis(80));
    assert!(
        !host_waiter.is_finished(),
        "fast host must wait for first observer even when active_observers == 0"
    );

    // First observer connects AFTER the host finished and receives Text + atomic FinishedUnsaved.
    let (mut client_stream, server_stream) = UnixStream::pair()?;
    let spool_for_observer = spool.clone();
    let path_for_observer = log_path.clone();
    let (tx, _rx) = mpsc::channel();
    let observer = thread::spawn(move || {
        handle_control(
            server_stream,
            turn,
            tx,
            &spool_for_observer,
            &path_for_observer,
        )
    });
    client::send(&mut client_stream, &TurnRequest::Observe { offset: 0 })?;

    let mut reader = BufReader::new(client_stream);
    crate::hosting::receive_reply::<()>(&mut reader)?;
    let ev1: Event = client::receive(&mut reader)?.context("missing OOB text")?;
    let ev2: Event = client::receive(&mut reader)?.context("missing OOB FinishedUnsaved")?;
    assert!(client::receive::<Event>(&mut reader)?.is_none());
    assert!(matches!(ev1.data, TurnEvent::Text(ref t) if t == "fast unsaved reply"));
    assert!(matches!(
        ev2.data,
        TurnEvent::FinishedUnsaved {
            status: TurnStatus::Complete,
            warning: HistoryWarning::SaveReply,
        }
    ));

    observer
        .join()
        .map_err(|_| anyhow!("observer thread panicked"))??;
    host_waiter
        .join()
        .map_err(|_| anyhow!("host waiter thread panicked"))?;
    Ok(())
}

#[test]
fn multi_observer_oob_delivery_waits_for_slow_second_observer() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let events_dir = dir.path().join("agent-events");
    crate::storage::private_dir(&events_dir)?;
    let turn = Uuid::new_v4();
    let log_path = events_path_in(&events_dir, &turn.to_string())?;
    drop(
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&log_path)?,
    );
    let readonly = File::open(&log_path)?;
    let spool = Arc::new(Spool::new(readonly, Some(log_path.clone())));

    // Observer 1 registers via real stream_events (fast observer).
    let (mut fast_client, fast_server) = UnixStream::pair()?;
    let spool_fast = spool.clone();
    let path_fast = log_path.clone();
    let (tx_fast, _rx_fast) = mpsc::channel();
    let fast_observer =
        thread::spawn(move || handle_control(fast_server, turn, tx_fast, &spool_fast, &path_fast));
    client::send(&mut fast_client, &TurnRequest::Observe { offset: 0 })?;

    // Observer 2 registers a slow ObserverGuard simulating a slower SSH window still draining.
    let slow_guard = ObserverGuard::register(&spool);
    let deadline = Instant::now() + Duration::from_secs(2);
    while spool.state.lock().unwrap().active_observers < 2 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(spool.state.lock().unwrap().active_observers, 2);

    assert!(
        spool
            .append(TurnEvent::Text("shared unsaved reply".into()))
            .is_err()
    );
    spool.fail_terminal_oob(TurnStatus::Complete, true);

    let spool_host = spool.clone();
    let host_waiter = thread::spawn(move || {
        spool_host.wait_for_oob_delivery(Duration::from_secs(3));
    });

    // Fast observer reads both OOB events (Text + atomic FinishedUnsaved) and finishes.
    let mut reader = BufReader::new(fast_client);
    crate::hosting::receive_reply::<()>(&mut reader)?;
    let _: Event = client::receive(&mut reader)?.context("missing text")?;
    let ev2: Event = client::receive(&mut reader)?.context("missing FinishedUnsaved")?;
    assert!(matches!(
        ev2.data,
        TurnEvent::FinishedUnsaved {
            status: TurnStatus::Complete,
            warning: HistoryWarning::SaveReply,
        }
    ));
    fast_observer
        .join()
        .map_err(|_| anyhow!("fast observer panicked"))??;

    // Even after fast observer drained (oob_drained == 1), host MUST stay alive while
    // slow observer still holds its ObserverGuard (active_observers == 1).
    thread::sleep(Duration::from_millis(80));
    assert_eq!(spool.state.lock().unwrap().oob_drained, 1);
    assert_eq!(spool.state.lock().unwrap().active_observers, 1);
    assert!(
        !host_waiter.is_finished(),
        "wait_for_oob_delivery must not exit while another observer is still attached"
    );

    // Once the slow observer finishes draining and drops its guard, host exits promptly.
    spool.mark_oob_drained();
    drop(slow_guard);
    host_waiter
        .join()
        .map_err(|_| anyhow!("host waiter panicked"))?;
    Ok(())
}

#[test]
fn hosted_cancel_outcome_reports_failure_and_retry_independently_of_observer_stream() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let attempts_file = dir.path().join("cancel_attempts.txt");
    let helper = dir.path().join("fake-control-helper");
    fs::write(
        &helper,
        format!(
            r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path

raw = sys.stdin.readline()
req = json.loads(raw)
agent_req = req["call"]["Agent"]["request"]
if "Observe" in agent_req:
    sys.stdout.write(json.dumps({{"error": {{"message": "observer disconnected"}}}}) + "\n")
    sys.stdout.flush()
    sys.exit(0)
if "Control" in agent_req:
    counter = Path({:?})
    n = int(counter.read_text()) if counter.exists() else 0
    counter.write_text(str(n + 1))
    if n == 0:
        sys.stdout.write(json.dumps({{"error": {{"message": "temporary stop failure"}}}}) + "\n")
    else:
        sys.stdout.write(json.dumps({{"ok": {{"value": None}}}}) + "\n")
    sys.stdout.flush()
    sys.exit(0)
sys.exit(1)
"#,
            attempts_file.display().to_string()
        ),
    )?;
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))?;

    let transport = Arc::new(AgentTransport::Local(helper));
    let running = attach(transport, dir.path().to_path_buf(), Uuid::new_v4(), None)?;

    // Wait for observer stream to disconnect and close (simulating disconnected desktop observer).
    let ev = running.events.recv_blocking()?;
    assert!(matches!(ev, TurnEvent::Disconnected(_)));
    running.events.close();

    // First Stop command fails -> delivered via cancel_with_outcome channel even though observer closed.
    let first = running.cancel_with_outcome()?.recv_blocking()?;
    assert!(
        first.is_err(),
        "expected first cancel command failure on outcome channel, got {first:?}"
    );

    // Retry Stop command succeeds -> delivered via cancel_with_outcome channel.
    let second = running.cancel_with_outcome()?.recv_blocking()?;
    assert!(
        second.is_ok(),
        "expected retry cancel command to succeed, got {second:?}"
    );
    assert_eq!(fs::read_to_string(&attempts_file)?.trim(), "2");
    Ok(())
}

#[test]
fn atomic_finished_unsaved_event_survives_immediate_disconnect_and_defaults_warning() -> Result<()>
{
    // Verify serde default for `warning` backwards compatibility.
    let decoded: TurnEvent = serde_json::from_str(r#"{"FinishedUnsaved":{"status":"Complete"}}"#)?;
    assert!(matches!(
        decoded,
        TurnEvent::FinishedUnsaved {
            status: TurnStatus::Complete,
            warning: HistoryWarning::SaveReply,
        }
    ));

    let mut ok_header = Vec::new();
    checked_reply(&mut ok_header, Ok(()))?;
    let ok_line = String::from_utf8(ok_header)?;

    let dir = tempfile::tempdir()?;
    let helper = dir.path().join("fake-oob-helper");
    fs::write(
        &helper,
        format!(
            r#"#!/usr/bin/env python3
import json, sys
_ = sys.stdin.readline()
sys.stdout.write({ok:?})
sys.stdout.write(json.dumps({{"next_offset": 0, "oob_seq": 0, "data": {{"Text": "unsaved atomic reply"}}}}) + "\n")
sys.stdout.write(json.dumps({{"next_offset": 0, "oob_seq": 1, "data": {{"FinishedUnsaved": {{"status": "Complete", "warning": "SaveReply"}}}}}}) + "\n")
sys.stdout.flush()
sys.exit(0)
"#,
            ok = ok_line
        ),
    )?;
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))?;

    let transport = Arc::new(AgentTransport::Local(helper));
    let running = attach(transport, dir.path().to_path_buf(), Uuid::new_v4(), None)?;
    let ev1 = running.events.recv_blocking()?;
    let ev2 = running.events.recv_blocking()?;
    assert!(matches!(ev1, TurnEvent::Text(ref t) if t == "unsaved atomic reply"));
    assert!(matches!(
        ev2,
        TurnEvent::FinishedUnsaved {
            status: TurnStatus::Complete,
            warning: HistoryWarning::SaveReply,
        }
    ));
    // Verify attach exited cleanly without reconnecting or emitting TurnEvent::Disconnected.
    thread::sleep(Duration::from_millis(350));
    assert!(
        running.events.try_recv().is_err(),
        "attach must terminate cleanly on atomic FinishedUnsaved without emitting Disconnected"
    );
    Ok(())
}
