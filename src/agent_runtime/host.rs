//! Run ACP turns on the notebook host independently of an editor connection.

use super::{
    AdapterConfig, AgentRuntime, AgentThread, HistoryWarning, NotebookLink, RunningTurn,
    ThreadStore, TurnContext, TurnEvent, TurnStatus, transport::Input,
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
        fs::{MetadataExt, OpenOptionsExt},
        net::{UnixListener, UnixStream},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Condvar, Mutex, mpsc},
    thread,
    time::Duration,
};
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
pub(crate) enum AgentCall {
    List,
    Fork(super::ConversationFork),
    Create { title: String, agent: AdapterConfig },
    Rename { thread: String, title: String },
    Delete { thread: String },
    Read { thread: String },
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
    data: TurnEvent,
}

fn socket_path(turn: Uuid) -> Result<PathBuf> {
    Ok(client::root()?.join(format!("{}.agent", turn.simple())))
}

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

pub(super) fn recover_turn_from_log(
    dir: &Path,
    turn_id: &str,
) -> io::Result<Option<RecoveredTurn>> {
    if dir.as_os_str().is_empty() {
        return Ok(None);
    }
    let Ok(path) = events_path_in(dir, turn_id) else {
        return Ok(None);
    };
    let file = match open_private_event_log(dir, &path) {
        Ok(file) => file,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut response = String::new();
    let mut activity = Vec::new();
    let mut links = Vec::new();
    let mut status = None;
    loop {
        line.clear();
        let count = reader
            .by_ref()
            .take(64 * 1024 * 1024)
            .read_until(b'\n', &mut line)?;
        if count == 0 || line.last() != Some(&b'\n') {
            break;
        }
        let Ok(event) = serde_json::from_slice::<TurnEvent>(&line) else {
            break;
        };
        match event {
            TurnEvent::Text(text) => response.push_str(&text),
            TurnEvent::Activity(text) => activity.push(text),
            TurnEvent::Link(link) => {
                if !links.contains(&link) {
                    links.push(link);
                }
            }
            TurnEvent::Finished(done) => {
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
    let Ok(path) = events_path_in(dir, turn_id) else {
        return false;
    };
    let Ok(file) = open_private_event_log(dir, &path) else {
        return false;
    };
    let is_old_enough = |f: &File| {
        f.metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= grace)
    };
    if !is_old_enough(&file) {
        return false;
    }
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut has_terminal = false;
    loop {
        line.clear();
        let Ok(count) = reader
            .by_ref()
            .take(64 * 1024 * 1024)
            .read_until(b'\n', &mut line)
        else {
            return false;
        };
        if count == 0 || line.last() != Some(&b'\n') {
            break;
        }
        let Ok(event) = serde_json::from_slice::<TurnEvent>(&line) else {
            break;
        };
        if matches!(event, TurnEvent::Finished(_)) {
            has_terminal = true;
            break;
        }
    }
    has_terminal && is_old_enough(reader.get_ref())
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
    state: Mutex<SpoolState>,
    change: Condvar,
}

struct SpoolState {
    file: File,
    end: u64,
    finished: bool,
}

impl Spool {
    fn new(file: File) -> Self {
        Self {
            state: Mutex::new(SpoolState {
                file,
                end: 0,
                finished: false,
            }),
            change: Condvar::new(),
        }
    }

    fn append(&self, event: TurnEvent) -> Result<()> {
        let bytes = client::encode(&event)?;
        let terminal = matches!(event, TurnEvent::Finished(_));
        let mut state = self.state.lock().expect("agent event state");
        if state.finished {
            return Ok(());
        }
        let base = state.end;
        if let Err(error) = state.file.write_all(&bytes).and_then(|()| {
            if terminal {
                state.file.sync_data()
            } else {
                Ok(())
            }
        }) {
            let _ = state.file.set_len(base);
            let _ = state.file.seek(SeekFrom::Start(base));
            return Err(error.into());
        }
        state.end += bytes.len() as u64;
        state.finished = terminal;
        self.change.notify_all();
        Ok(())
    }

    /// Fsync the durable terminal `Finished` event BEFORE writing or announcing
    /// `RecoveredReply`, so observers never receive a recovery confirmation
    /// before the terminal record is durable on disk.
    fn append_terminal(&self, status: TurnStatus, emit_recovered_warning: bool) -> Result<()> {
        let finished_bytes = client::encode(&TurnEvent::Finished(status))?;
        let recovered_bytes = emit_recovered_warning
            .then(|| client::encode(&TurnEvent::HistoryWarning(HistoryWarning::RecoveredReply)))
            .transpose()?;
        let mut state = self.state.lock().expect("agent event state");
        if state.finished {
            return Ok(());
        }
        let base = state.end;
        if let Err(error) = state
            .file
            .write_all(&finished_bytes)
            .and_then(|()| state.file.sync_data())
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
                .and_then(|()| state.file.sync_data())
            {
                Ok(()) => final_end += warning_bytes.len() as u64,
                Err(error) => {
                    // Finished is already durable on disk; roll back only the partial
                    // trailing warning and still expose the durable Finished event.
                    let _ = state.file.set_len(after_finished);
                    let _ = state.file.seek(SeekFrom::Start(after_finished));
                    let _ = state.file.sync_data();
                    state.end = after_finished;
                    state.finished = true;
                    self.change.notify_all();
                    return Err(error.into());
                }
            }
        }
        state.end = final_end;
        state.finished = true;
        self.change.notify_all();
        Ok(())
    }

    fn finish(&self) {
        let mut state = self.state.lock().expect("agent event state");
        state.finished = true;
        self.change.notify_all();
    }

    fn tail(&self, offset: u64) -> (u64, bool) {
        let state = self.state.lock().expect("agent event state");
        let state = self
            .change
            .wait_while(state, |state| state.end <= offset && !state.finished)
            .expect("agent event state");
        (state.end, state.finished)
    }
}

pub(crate) fn run_process() -> Result<()> {
    let packet = client::receive::<StartProcess>(&mut io::stdin().lock())?
        .context("missing host agent turn")?;
    let turn = packet.start.turn;
    let mut ready = io::stdout();
    let outcome = prepare_turn(packet);
    let (runtime, mut running, listener, _guard, log, path) = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            checked_reply::<()>(&mut ready, Err(error))?;
            return Ok(());
        }
    };
    checked_reply(&mut ready, Ok(running.created_thread.clone()))?;
    let spool = Arc::new(Spool::new(log));
    let control = running.control.clone();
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
    let result = (|| -> Result<()> {
        loop {
            let event = match running.events.recv_blocking() {
                Ok(event) => event,
                Err(_) => bail!("the agent closed before finishing"),
            };
            if matches!(event, TurnEvent::HistoryWarning(HistoryWarning::SaveReply)) {
                save_warning = true;
                continue;
            }
            if let TurnEvent::Finished(status) = event {
                spool.append_terminal(status, save_warning)?;
                break;
            }
            spool.append(event)?;
        }
        Ok(())
    })();
    spool.finish();
    if result.is_err() {
        running.shutdown_and_join(Duration::from_secs(3));
    } else {
        running.join_within(Duration::from_secs(3));
    }
    // The process can exit as soon as all events are durable and the worker has stopped.
    drop(running);
    drop(runtime);
    drop(control_thread);
    result
}

type Prepared = (
    AgentRuntime,
    RunningTurn,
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
    log_cleanup.disarm();
    Ok((runtime, handle, listener, guard, log, path))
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
    let spool = Spool::new(spool_file);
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
    file.seek(SeekFrom::Start(offset))?;
    checked_reply(output, Ok(()))?;
    let mut file = BufReader::new(file);
    loop {
        let end = match spool {
            Some(spool) => {
                let (end, finished) = spool.tail(offset);
                if offset >= end && finished {
                    break;
                }
                end
            }
            None => file.get_ref().metadata()?.len(),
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
            if matches!(event, TurnEvent::Finished(_)) {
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
                    data: event,
                },
            )?;
            output.flush()?;
            line.clear();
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
    let (control, requests) = mpsc::channel();
    let control_transport = transport.clone();
    let root = project.clone();
    let control_events = events.clone();
    thread::Builder::new()
        .name("host-agent-control".into())
        .spawn(move || {
            for input in requests {
                let command = match input {
                    Input::Cancel(_) => Control::Cancel,
                    Input::Answer {
                        request, option, ..
                    } => Control::Answer { request, option },
                    _ => continue,
                };
                if let Err(error) =
                    control_transport.call::<()>(&root, AgentCall::Control { turn, command })
                {
                    eprintln!("Turbobook host agent control: {error:#}");
                    let _ = control_events.send_blocking(TurnEvent::ControlFailed(
                        "The notebook host did not accept the agent decision. Reconnect to check its status.".into(),
                    ));
                }
            }
        })?;
    thread::Builder::new()
        .name("host-agent-events".into())
        .spawn(move || {
            let mut offset = 0;
            let mut interruptions = 0;
            let mut saw_same_offset_warning = false;
            while interruptions < 3 && !events.is_closed() {
                let stream = transport.stream(&project, AgentCall::Observe { turn, offset });
                match stream {
                    Ok(mut stream) => loop {
                        let event = client::receive::<Event>(&mut stream);
                        let Ok(Some(event)) = event else {
                            break;
                        };
                        let is_recovered_warning = matches!(
                            event.data,
                            TurnEvent::HistoryWarning(HistoryWarning::RecoveredReply)
                        );
                        if event.next_offset < offset
                            || (event.next_offset == offset
                                && (!is_recovered_warning || saw_same_offset_warning))
                        {
                            break;
                        }
                        let finished = matches!(event.data, TurnEvent::Finished(_));
                        let next_offset = event.next_offset;
                        if events.send_blocking(event.data).is_err() || finished {
                            return;
                        }
                        if next_offset == offset {
                            saw_same_offset_warning = true;
                        } else {
                            offset = next_offset;
                            saw_same_offset_warning = false;
                        }
                        interruptions = 0;
                    },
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
        control,
        cancel_on_drop: false,
        worker: None,
    })
}

#[test]
fn reconnect_retains_provider_step_and_elapsed_origin() -> Result<()> {
    use super::ProviderPhase;
    use std::time::SystemTime;

    let log = tempfile::NamedTempFile::new()?;
    let spool = Spool::new(log.reopen()?);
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
    let spool = Spool::new(log.reopen()?);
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
    let bad_spool = Spool::new(readonly_file);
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
