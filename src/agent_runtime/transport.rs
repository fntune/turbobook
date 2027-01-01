use super::AdapterConfig;
use super::{TurnEvent, TurnStatus, UserError, Work, acp, disable_scope};
use anyhow::{Context, Result, anyhow, ensure};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    fmt,
    io::{BufRead, BufReader, Read, Write},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicI32, Ordering},
        mpsc::{self, Receiver, Sender, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

pub(super) enum Input {
    Packet(Result<Value>, SyncSender<()>),
    WriteFailed(std::io::Error),
    Cancel(String),
    Answer {
        turn: String,
        request: String,
        option: Option<String>,
    },
}

struct Process {
    child: Child,
    outbox: SyncSender<Vec<u8>>,
    stderr: Arc<Mutex<VecDeque<u8>>>,
    stderr_done: Option<Receiver<()>>,
    child_pgid: Arc<AtomicI32>,
}

const STDERR_LIMIT: usize = 8 * 1024;

#[cfg(test)]
#[test]
fn stderr_keeps_only_the_tail() {
    let input = [vec![b'a'; STDERR_LIMIT * 3], b"last message\n".to_vec()].concat();
    let tail = Mutex::new(VecDeque::new());
    read_stderr(input.as_slice(), &tail);
    let expected = &input[input.len() - STDERR_LIMIT..];
    assert_eq!(tail.into_inner().unwrap().make_contiguous(), expected);
}

fn read_stderr(mut reader: impl Read, tail: &Mutex<VecDeque<u8>>) {
    let mut bytes = [0; 4096];
    loop {
        match reader.read(&mut bytes) {
            Ok(0) => break,
            Ok(count) => {
                let mut tail = tail.lock().expect("agent stderr");
                let discard = (tail.len() + count).saturating_sub(STDERR_LIMIT);
                tail.drain(..discard);
                tail.extend(&bytes[..count]);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                eprintln!("Turbobook agent stderr: {error}");
                break;
            }
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let pgid = self.child.id() as i32;
        // The adapter and its tool servers are launched in a dedicated process group.
        unsafe {
            libc::killpg(pgid, libc::SIGKILL);
        }
        let _ = self.child.wait();
        let _ = self
            .child_pgid
            .compare_exchange(pgid, 0, Ordering::SeqCst, Ordering::SeqCst);
    }
}

#[derive(Debug)]
struct RpcError {
    code: i64,
    message: String,
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (ACP {})", self.message, self.code)
    }
}

impl std::error::Error for RpcError {}

#[derive(Debug)]
pub(super) struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("The agent turn was cancelled.")
    }
}

impl std::error::Error for Cancelled {}

struct Permission {
    id: Value,
    options: Vec<(String, String)>,
}

#[derive(Clone, Copy)]
enum Reopen {
    Load,
    Resume,
}

pub(super) struct Transport {
    process: Option<Process>,
    directory: TempDir,
    pub(super) tx: Sender<Input>,
    rx: Receiver<Input>,
    next_id: u64,
    session: Option<String>,
    pub(super) last_turn: Option<String>,
    reopen: Option<Reopen>,
    embedded: bool,
    auth: Vec<(String, String)>,
    permissions: HashMap<String, Permission>,
}

impl Transport {
    pub(super) fn new(dir: &Path) -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        Ok(Self {
            process: None,
            directory: tempfile::Builder::new().prefix("agent-").tempdir_in(dir)?,
            tx,
            rx,
            next_id: 0,
            session: None,
            last_turn: None,
            reopen: None,
            embedded: false,
            auth: Vec::new(),
            permissions: HashMap::new(),
        })
    }

    pub(super) fn scope(&self) -> PathBuf {
        self.directory.path().join("scope")
    }
    pub(super) fn can_reopen(&self) -> bool {
        self.reopen.is_some()
    }

    pub(super) fn reusable(&self) -> bool {
        self.process.is_some() && self.session.is_some()
    }

    fn launch(
        &mut self,
        agent: &AdapterConfig,
        project: &Path,
        child_pgid: &Arc<AtomicI32>,
    ) -> Result<()> {
        let mut command = Command::new(&agent.executable);
        if crate::guided::fx::managed(agent) {
            command.env("FX_HOME", crate::guided::fx::prepare()?);
        }
        let mut child = command
            .args(&agent.arguments)
            .current_dir(project)
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("start {}", agent.executable.display()))
            .context(UserError(
                "The agent did not start. Check the agent in Settings.",
            ))?;
        child_pgid.store(child.id() as i32, Ordering::SeqCst);
        let mut input = child.stdin.take().expect("piped adapter input");
        let output = child.stdout.take().expect("piped adapter output");
        let (outbox, outgoing) = mpsc::sync_channel::<Vec<u8>>(32);
        let stderr = child.stderr.take().expect("piped adapter errors");
        let tail = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_LIMIT)));
        let (done, stderr_done) = mpsc::channel();
        self.process = Some(Process {
            child,
            outbox,
            stderr: tail.clone(),
            stderr_done: Some(stderr_done),
            child_pgid: child_pgid.clone(),
        });
        thread::Builder::new()
            .name("agent-error-reader".into())
            .spawn(move || {
                read_stderr(stderr, &tail);
                let _ = done.send(());
            })?;
        // Keep cancellation available when the adapter stops reading a large prompt.
        let errors = self.tx.clone();
        thread::Builder::new()
            .name("agent-protocol-writer".into())
            .spawn(move || {
                for packet in outgoing {
                    if let Err(error) = input.write_all(&packet) {
                        let _ = errors.send(Input::WriteFailed(error));
                        break;
                    }
                }
            })?;
        let tx = self.tx.clone();
        thread::Builder::new()
            .name("agent-protocol-reader".into())
            .spawn(move || {
                let mut lines = BufReader::new(output);
                let mut bytes = Vec::new();
                loop {
                    bytes.clear();
                    let packet = (|| -> Result<Value> {
                        // Bound a single protocol message, including an adapter that never writes a newline.
                        lines
                            .by_ref()
                            .take(16 * 1024 * 1024)
                            .read_until(b'\n', &mut bytes)?;
                        ensure!(
                            !bytes.is_empty(),
                            UserError("The agent closed its connection.")
                        );
                        ensure!(
                            bytes.ends_with(b"\n"),
                            "Incomplete or oversized ACP message."
                        );
                        serde_json::from_slice(&bytes).context("invalid ACP message")
                    })();
                    let done = packet.is_err();
                    // Backpressure prevents a fast adapter from queuing all of its output in memory.
                    let (ack, ready) = mpsc::sync_channel(0);
                    if tx.send(Input::Packet(packet, ack)).is_err() || ready.recv().is_err() || done
                    {
                        break;
                    }
                }
            })?;
        Ok(())
    }

    pub(super) fn run(
        &mut self,
        agent: &AdapterConfig,
        helper: &Path,
        new_session: bool,
        work: &mut Work,
    ) -> Result<TurnStatus> {
        match self.run_inner(agent, helper, new_session, work) {
            Err(e) if e.is::<Cancelled>() => {
                self.process.take();
                Ok(TurnStatus::Cancelled)
            }
            Err(error) => {
                if let Some(mut process) = self.process.take() {
                    let exited = process.child.try_wait().ok().flatten();
                    let stderr = process.stderr.clone();
                    // Drop the process before waiting for its pipes to close.
                    let done = process.stderr_done.take();
                    drop(process);
                    if let Some(done) = done {
                        let _ = done.recv_timeout(Duration::from_millis(100));
                    }
                    let mut tail = stderr.lock().expect("agent stderr");
                    if !tail.is_empty() {
                        eprintln!(
                            "Turbobook agent stderr{exited_hint}: {}",
                            String::from_utf8_lossy(tail.make_contiguous()),
                            exited_hint =
                                exited.map_or(String::new(), |status| format!(" ({status})"))
                        );
                    }
                }
                Err(error)
            }
            result => result,
        }
    }

    fn run_inner(
        &mut self,
        agent: &AdapterConfig,
        helper: &Path,
        new_session: bool,
        work: &mut Work,
    ) -> Result<TurnStatus> {
        if let Some(cli) = agent.cli {
            return cli.run(agent, work, &self.rx, new_session);
        }
        if self.process.is_none() {
            let cwd = if crate::guided::fx::managed(agent) {
                ensure!(
                    work.turn.context.policy.is_some(),
                    "A managed fx connection needs a notebook policy."
                );
                let dir = work.store.local_dir().join("fx-workspace");
                crate::storage::private_dir(&dir)?;
                dir
            } else {
                work.store.project.clone()
            };
            self.launch(agent, &cwd, &work.child_pgid)?;
            let init_raw = self.call("initialize",json!({
                "protocolVersion":1,"clientCapabilities":{"session":{"notices":{}}},
                "clientInfo":{"name":"turbobook","title":"Turbobook","version":env!("CARGO_PKG_VERSION")}
            }),work)?;
            let init: acp::InitializeResponse =
                serde_json::from_value(init_raw).context("invalid ACP initialize response")?;
            ensure!(
                init.is_supported_protocol(),
                UserError("This agent is incompatible. Choose a different agent in Settings.")
            );
            self.reopen = if init
                .agent_capabilities
                .session_capabilities
                .supports_resume()
            {
                Some(Reopen::Resume)
            } else if init.agent_capabilities.load_session {
                Some(Reopen::Load)
            } else {
                None
            };
            self.embedded = init.agent_capabilities.prompt_capabilities.embedded_context;
            self.auth = init.supported_auth_methods();
            let existing = work.row.session.clone().filter(|_| !new_session);
            let env = ["TURBOBOOK_STATE_DIR", "TURBOBOOK_RUNTIME_DIR"]
                .into_iter()
                .filter_map(|name| {
                    std::env::var(name)
                        .ok()
                        .map(|value| json!({"name":name,"value":value}))
                })
                .collect::<Vec<_>>();
            let mut args = json!({"cwd":cwd, "mcpServers":[{
                "name":"turbobook","command":helper,"args":["mcp","--project",work.store.project,"--scope-file",self.scope()],"env":env
            }]});
            if work.turn.context.policy.is_some() {
                args["mcpServers"][0]["args"]
                    .as_array_mut()
                    .expect("fixed MCP arguments")
                    .push(json!("--managed"));
                args["mcpServers"][0]["_meta"] = json!({"fx":{"shared":false,"alwaysLoaded":true}});
            }
            let method = if let Some(session) = &existing {
                args["sessionId"] = json!(session);
                match self.reopen {
                    Some(Reopen::Resume) => "session/resume",
                    Some(Reopen::Load) => "session/load",
                    None => {
                        return Ok(TurnStatus::NeedsNewSession(
                            "This agent cannot load its earlier messages.".into(),
                        ));
                    }
                }
            } else {
                "session/new"
            };
            let mut result = self.call(method, args.clone(), work);
            if result.as_ref().is_err_and(|err| {
                err.downcast_ref::<RpcError>()
                    .is_some_and(|e| e.code == -32000)
            }) {
                self.authenticate(work)?;
                result = self.call(method, args, work);
            }
            let data = match result {
                Err(e)
                    if existing.is_some()
                        && e.downcast_ref::<RpcError>()
                            .is_some_and(|e| e.code != -32000) =>
                {
                    eprintln!("Turbobook agent conversation: {e:#}");
                    return Ok(TurnStatus::NeedsNewSession(
                        "The agent could not load its earlier messages.".into(),
                    ));
                }
                other => other?,
            };
            self.session = Some(match existing {
                Some(session) => session,
                None => {
                    let created: acp::NewSessionResponse =
                        serde_json::from_value(data).context("invalid ACP session/new response")?;
                    created
                        .session_id
                        .filter(|s| !s.is_empty())
                        .context("agent returned no session ID")?
                }
            });
        }
        let session = self.session.clone().context("missing active ACP session")?;
        work.activate(&session)?;
        let result = self.call(
            "session/prompt",
            json!({"sessionId":session,"prompt":work.prompt(self.embedded)}),
            work,
        )?;
        let response: acp::PromptResponse =
            serde_json::from_value(result).context("invalid ACP session/prompt response")?;
        let stop = response
            .stop_reason
            .context("agent returned no stop reason")?;
        match stop {
            acp::StopReason::EndTurn => Ok(TurnStatus::Complete),
            acp::StopReason::Cancelled => Ok(TurnStatus::Cancelled),
            acp::StopReason::MaxTokens => Ok(TurnStatus::Failed(
                "The agent reached its reply length limit.".into(),
            )),
            acp::StopReason::MaxTurnRequests => Ok(TurnStatus::Failed(
                "The agent reached its request limit.".into(),
            )),
            acp::StopReason::Refusal => Ok(TurnStatus::Failed(
                "The agent declined this request.".into(),
            )),
            acp::StopReason::Other(other) => {
                eprintln!("Turbobook agent stop reason: {other}");
                Ok(TurnStatus::Failed(
                    "The agent stopped before it finished the reply.".into(),
                ))
            }
        }
    }

    fn authenticate(&mut self, work: &mut Work) -> Result<()> {
        ensure!(
            !self.auth.is_empty(),
            UserError("Sign in with the selected agent, then send a new message.")
        );
        let request = uuid::Uuid::new_v4().to_string();
        work.send(TurnEvent::Permission {
            request_id: request.clone(),
            title: "Sign in with the selected agent".into(),
            options: self.auth.clone(),
        })?;
        loop {
            match self.rx.recv()? {
                Input::Cancel(turn) if turn == work.turn.id => return Err(Cancelled.into()),
                Input::Answer {
                    turn,
                    request: id,
                    option,
                } if turn == work.turn.id && request == id => {
                    let method = option.ok_or(Cancelled)?;
                    ensure!(
                        self.auth.iter().any(|(id, _)| id == &method),
                        "Unknown authentication method."
                    );
                    self.call("authenticate", json!({"methodId":method}), work)?;
                    return Ok(());
                }
                Input::WriteFailed(error) => return Err(error).context("send the ACP message"),
                Input::Packet(packet, ack) => {
                    let _ = ack.send(());
                    let packet: acp::IncomingPacket =
                        serde_json::from_value(packet?).context("invalid ACP message")?;
                    ensure!(
                        packet.jsonrpc == acp::JSONRPC_VERSION,
                        "Invalid JSON-RPC version from the agent."
                    );
                    if packet.method.is_some() {
                        self.incoming(&packet, false, work)?;
                    }
                }
                _ => {}
            }
        }
    }

    fn write(&mut self, message: &Value) -> Result<()> {
        let mut packet = serde_json::to_vec(message)?;
        packet.push(b'\n');
        self.process
            .as_ref()
            .context("agent disconnected")?
            .outbox
            .try_send(packet)
            .map_err(|_| anyhow!("The agent stopped reading ACP messages."))
    }

    fn call(&mut self, method: &str, params: Value, work: &mut Work) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        self.write(&json!({"jsonrpc":"2.0","method":method,"id":id,"params":params}))?;
        let prompt = method == "session/prompt";
        let mut cancelled = false;
        let mut deadline = if prompt || method == "authenticate" {
            None
        } else {
            Some(Instant::now() + Duration::from_secs(60))
        };
        loop {
            let input = match deadline {
                Some(until) if until <= Instant::now() => {
                    if cancelled {
                        return Err(Cancelled.into());
                    }
                    return Err(anyhow!("agent request {method} timed out"))
                        .context(UserError("The agent did not respond in time."));
                }
                Some(until) => self
                    .rx
                    .recv_timeout(until.saturating_duration_since(Instant::now()))
                    .map_err(|e| {
                        if cancelled {
                            anyhow!(Cancelled)
                        } else {
                            anyhow!(e)
                                .context(format!("agent request {method}"))
                                .context(UserError("The agent did not respond in time."))
                        }
                    })?,
                None => self.rx.recv()?,
            };
            match input {
                Input::Cancel(turn) if turn == work.turn.id && !cancelled => {
                    cancelled = true;
                    disable_scope(&self.scope())?;
                    if !prompt {
                        return Err(Cancelled.into());
                    }
                    self.write(&json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":self.session}}))?;
                    for (_, permission) in std::mem::take(&mut self.permissions) {
                        self.respond(permission, None)?;
                    }
                    deadline = Some(Instant::now() + Duration::from_secs(3));
                }
                Input::Answer {
                    turn,
                    request,
                    option,
                } if turn == work.turn.id => {
                    if let Some(permission) = self.permissions.remove(&request) {
                        self.respond(permission, option.as_deref())?;
                    }
                }
                Input::WriteFailed(error) => return Err(error).context("send the ACP message"),
                Input::Packet(packet, ack) => {
                    let _ = ack.send(());
                    let packet: acp::IncomingPacket =
                        serde_json::from_value(packet?).context("invalid ACP message")?;
                    ensure!(
                        packet.jsonrpc == acp::JSONRPC_VERSION,
                        "Invalid JSON-RPC version from the agent."
                    );
                    if packet.method.is_some() {
                        self.incoming(&packet, prompt && !cancelled, work)?;
                    } else if packet.id.as_ref().and_then(Value::as_u64) == Some(id) {
                        for (_, permission) in std::mem::take(&mut self.permissions) {
                            self.respond(permission, None)?;
                        }
                        if let Some(err) = packet.error {
                            if cancelled {
                                return Err(Cancelled.into());
                            }
                            return Err(RpcError {
                                code: err.code(),
                                message: err.message().to_owned(),
                            }
                            .into());
                        }
                        return packet.result.context("missing ACP response result");
                    }
                }
                _ => {}
            }
        }
    }

    fn respond(&mut self, permission: Permission, option: Option<&str>) -> Result<()> {
        let selected = option.filter(|id| permission.options.iter().any(|(valid, _)| valid == id));
        let response = acp::RequestPermissionResponse {
            outcome: match selected {
                Some(id) => acp::RequestPermissionOutcome::Selected {
                    option_id: id.to_owned(),
                },
                None => acp::RequestPermissionOutcome::Cancelled,
            },
        };
        self.write(&json!({
            "jsonrpc": acp::JSONRPC_VERSION,
            "id": permission.id,
            "result": response,
        }))
    }

    fn incoming(
        &mut self,
        packet: &acp::IncomingPacket,
        active: bool,
        work: &mut Work,
    ) -> Result<()> {
        let method = packet.method.as_deref().context("invalid ACP method")?;
        let params = packet.params.clone().unwrap_or(Value::Null);
        if let Some(id) = &packet.id {
            if method != "session/request_permission" {
                return self.write(&json!({
                    "jsonrpc": acp::JSONRPC_VERSION,
                    "id": id,
                    "error": {"code": -32601, "message": "Client method not supported"},
                }));
            }
            let parsed: acp::RequestPermissionParams =
                serde_json::from_value(params).unwrap_or_default();
            let active = active
                && parsed
                    .session_id
                    .as_deref()
                    .is_some_and(|s| Some(s) == self.session.as_deref());
            let options = parsed.valid_options();
            let permission = Permission {
                id: id.clone(),
                options: options.clone(),
            };
            if !active || options.is_empty() || crate::guided::fx::managed(&work.row.agent) {
                return self.respond(permission, None);
            }
            let request = uuid::Uuid::new_v4().to_string();
            self.permissions.insert(request.clone(), permission);
            work.send(TurnEvent::Permission {
                request_id: request,
                title: parsed.title().into(),
                options,
            })?;
        } else if method == "session/update" {
            let parsed: acp::SessionUpdateParams =
                serde_json::from_value(params).unwrap_or_default();
            let active = active
                && parsed
                    .session_id
                    .as_deref()
                    .is_some_and(|s| Some(s) == self.session.as_deref());
            if active && let Some(update) = &parsed.update {
                work.update(update)?;
            }
        }
        Ok(())
    }
}
