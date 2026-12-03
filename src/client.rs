use crate::{protocol::*, storage};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{ffi::OsStrExt, net::UnixStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const MAX_FRAME: u64 = 64 * 1024 * 1024;

#[derive(Clone)]
pub struct Client {
    root: PathBuf,
    id: String,
    actor: String,
}

pub struct Attachment {
    stream: UnixStream,
    id: String,
}

pub struct SessionSubscription {
    reader: BufReader<UnixStream>,
}

impl SessionSubscription {
    pub(crate) fn from_stream(stream: UnixStream) -> Self {
        Self {
            reader: BufReader::new(stream),
        }
    }

    pub fn recv(&mut self) -> Result<Option<StreamFrame>> {
        let Some(frame): Option<SubscriptionFrame> = receive(&mut self.reader)? else {
            return Ok(None);
        };
        let frame = match frame {
            SubscriptionFrame::Projection(projection) => StreamFrame::Projection(projection),
            SubscriptionFrame::Resumed(cursor) => StreamFrame::Resumed(cursor),
            SubscriptionFrame::Change(change) => StreamFrame::Change(change),
            SubscriptionFrame::ProjectionStart(cursor) => {
                let fragments = ProjectionFragments {
                    stream: &mut self.reader,
                    chunk: io::Cursor::new(Vec::new()),
                    finished: false,
                };
                let SubscriptionFrame::Projection(projection) =
                    serde_json::from_reader(BufReader::new(fragments))?
                else {
                    bail!("projection fragments did not contain a projection");
                };
                ensure!(
                    projection.cursor == cursor,
                    "projection cursor did not match its first frame"
                );
                StreamFrame::Projection(projection)
            }
            SubscriptionFrame::ProjectionChunk(_) | SubscriptionFrame::ProjectionEnd => {
                bail!("projection fragment arrived without a start frame");
            }
        };
        Ok(Some(frame))
    }

    pub fn shutdown_handle(&self) -> Result<UnixStream> {
        Ok(self.reader.get_ref().try_clone()?)
    }
}

struct ProjectionFragments<'a> {
    stream: &'a mut BufReader<UnixStream>,
    chunk: io::Cursor<Vec<u8>>,
    finished: bool,
}

impl Read for ProjectionFragments<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if self.finished || output.is_empty() {
            return Ok(0);
        }
        let copied = self.chunk.read(output)?;
        if copied > 0 {
            return Ok(copied);
        }
        let max_data = PROJECTION_CHUNK_BYTES.div_ceil(3) * 4;
        let frame =
            receive_with_limit(self.stream, max_data as u64 + 128).map_err(io::Error::other)?;
        match frame {
            Some(SubscriptionFrame::ProjectionEnd) => {
                self.finished = true;
                Ok(0)
            }
            Some(SubscriptionFrame::ProjectionChunk(data)) if data.len() <= max_data => {
                let bytes = STANDARD.decode(data).map_err(io::Error::other)?;
                if bytes.is_empty() || bytes.len() > PROJECTION_CHUNK_BYTES {
                    return Err(io::Error::other("invalid projection fragment size"));
                }
                self.chunk = io::Cursor::new(bytes);
                self.chunk.read(output)
            }
            _ => Err(io::Error::other(
                "invalid or incomplete projection fragments",
            )),
        }
    }
}

impl Drop for SessionSubscription {
    fn drop(&mut self) {
        let _ = self.reader.get_ref().shutdown(std::net::Shutdown::Both);
    }
}

impl Attachment {
    pub fn id(&self) -> &str {
        &self.id
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

pub fn recent() -> Result<Vec<PathBuf>> {
    storage::recent()
}

impl Client {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn open(path: Option<&Path>, lifetime: Lifetime, python: Option<&Path>) -> Result<Self> {
        Self::open_with_executable(path, lifetime, python, &std::env::current_exe()?)
    }

    /// Start a new session with this executable or join the existing session for the path.
    pub fn open_with_executable(
        path: Option<&Path>,
        lifetime: Lifetime,
        python: Option<&Path>,
        executable: &Path,
    ) -> Result<Self> {
        Self::try_open(path, lifetime, python, executable, 2)
    }

    fn try_open(
        path: Option<&Path>,
        lifetime: Lifetime,
        python: Option<&Path>,
        executable: &Path,
        retries: usize,
    ) -> Result<Self> {
        let absolute = path.map(storage::absolute).transpose()?;
        let root = root()?;
        let registry = registry_lock(&root)?;
        if let Some(path) = &absolute
            && let Some(client) = lookup(&root, path)?
        {
            drop(registry);
            match client.ping() {
                Ok(reply) => {
                    reply.checked()?;
                    return Ok(client);
                }
                Err(_) if retries > 0 => {
                    return Self::try_open(Some(path), lifetime, python, executable, retries - 1);
                }
                Err(error) => return Err(error),
            }
        }

        let id = uuid::Uuid::new_v4().simple().to_string();
        let client = Self {
            root: root.clone(),
            id,
            actor: "cli".into(),
        };
        let config = Config::new(&client, absolute, lifetime, python)?;
        let listener = std::os::unix::net::UnixListener::bind(client.socket())?;
        if let Err(error) = storage::write_json(&client.config_path(), &config) {
            let _ = client.cleanup_files();
            return Err(error);
        }

        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        let fd = listener.as_raw_fd();
        let mut command = Command::new(executable);
        command
            .args(["__serve", &client.id])
            .env("TURBOBOOK_RUNTIME_DIR", &root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            command.pre_exec(move || {
                // Descriptor 3 is part of the private parent-child startup contract.
                if libc::dup2(fd, 3) < 0
                    || libc::fcntl(3, libc::F_SETFD, 0) < 0
                    || libc::setsid() < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                let _ = client.cleanup_files();
                return Err(error.into());
            }
        };
        drop(listener);
        if let Some(path) = &config.path
            && let Err(error) = write_binding(&root, path, &client.id)
        {
            let _ = child.kill();
            let _ = child.wait();
            let _ = client.cleanup_files();
            return Err(error);
        }
        if config.path.is_none()
            && lifetime == Lifetime::Editor
            && let Err(error) = claim_untitled(&client)
        {
            let _ = child.kill();
            let _ = child.wait();
            let _ = client.cleanup_files();
            return Err(error);
        }
        drop(registry);
        let reply = client.call(Request::Ping).and_then(Reply::checked);
        if let Err(error) = reply {
            let _ = child.kill();
            let _ = child.wait();
            let _ = client.cleanup_files();
            return Err(error).context("start notebook session");
        }
        thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(client)
    }

    pub fn connect(path: Option<&Path>, id: Option<&str>) -> Result<Self> {
        let root = root()?;
        let _lock = registry_lock(&root)?;
        if let Some(id) = id {
            validate_id(id)?;
            let client = Self {
                root,
                id: id.into(),
                actor: "cli".into(),
            };
            ensure!(client.stream().is_ok(), "session {id} is unavailable");
            return Ok(client);
        }
        if let Some(path) = path {
            let normalized = storage::absolute(path)?;
            return lookup(&root, &normalized)?
                .with_context(|| format!("no live session for {}", normalized.display()));
        }
        let mut sessions = discover(&root)?.into_iter();
        let client = sessions.next().context("no live sessions")?;
        ensure!(sessions.next().is_none(), "specify --notebook or --session");
        Ok(client)
    }

    pub fn for_notebook(path: &Path) -> Result<Option<Self>> {
        let root = root()?;
        let _registry = registry_lock(&root)?;
        lookup(&root, &storage::absolute(path)?)
    }

    pub fn list() -> Result<Vec<Self>> {
        discover(&root()?)
    }

    pub fn named(mut self, actor: String) -> Self {
        self.actor = actor;
        self
    }

    pub fn call(&self, request: Request) -> Result<Reply> {
        self.call_as(request, &self.actor)
    }

    pub fn call_as(&self, request: Request, actor: &str) -> Result<Reply> {
        let mut stream = self.stream()?;
        send(
            &mut stream,
            &Envelope {
                version: 1,
                actor: actor.into(),
                request,
            },
        )?;
        receive(&mut BufReader::new(stream))?.context("session ended before sending a reply")
    }

    fn ping(&self) -> Result<Reply> {
        // Sessions started by an older binary do not recognize Ping.
        self.call(Request::Ping)
            .or_else(|_| self.call(Request::Snapshot))
    }

    pub fn attach(&self) -> Result<Attachment> {
        self.attach_with(Request::Attach)
    }

    pub fn attach_as(&self, kind: ActorKind) -> Result<Attachment> {
        self.attach_with(Request::AttachAs { kind })
    }

    fn attach_with(&self, request: Request) -> Result<Attachment> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let mut stream = self.stream()?;
        send(
            &mut stream,
            &Envelope {
                version: 1,
                actor: id.clone(),
                request,
            },
        )?;
        let mut reader = BufReader::new(stream);
        let reply: Reply = receive(&mut reader)?.context("session ended while attaching")?;
        reply.checked()?;
        Ok(Attachment {
            stream: reader.into_inner(),
            id,
        })
    }

    pub fn subscribe(&self, after: Option<Cursor>) -> Result<SessionSubscription> {
        let mut stream = self.stream()?;
        send(
            &mut stream,
            &Envelope {
                version: STREAM_PROTOCOL_VERSION,
                actor: self.actor.clone(),
                request: Request::Subscribe { after },
            },
        )?;
        Ok(SessionSubscription::from_stream(stream))
    }

    pub fn output_range(&self, target: OutputTarget) -> Result<OutputRange> {
        let Reply::OutputRange(range) = self.call(Request::OutputRange { target })?.checked()?
        else {
            bail!("invalid output range reply");
        };
        Ok(range)
    }

    pub fn fetch_output(&self, range: &OutputRange, index: usize) -> Result<Output> {
        if index >= range.count {
            return Err(SessionRefusal {
                cause: None,
                code: "not_found".into(),
                message: "output does not exist".into(),
            }
            .into());
        }
        let mut bytes = Vec::new();
        let mut total = None;
        loop {
            let request = Request::FetchOutput {
                owner: range.owner.clone(),
                index,
                offset: bytes.len(),
            };
            let Reply::OutputChunk(chunk) = self.call(request)?.checked()? else {
                bail!("invalid output reply");
            };
            ensure!(
                chunk.offset == bytes.len()
                    && total.is_none_or(|total| total == chunk.total)
                    && chunk.data.len() <= OUTPUT_CHUNK_BYTES.div_ceil(3) * 4,
                "invalid output chunk"
            );
            let piece = STANDARD.decode(chunk.data)?;
            ensure!(
                !piece.is_empty()
                    && piece.len() <= OUTPUT_CHUNK_BYTES
                    && piece.len() <= chunk.total.saturating_sub(bytes.len()),
                "invalid output chunk size"
            );
            bytes.extend_from_slice(&piece);
            if bytes.len() == chunk.total {
                return Ok(serde_json::from_slice(&bytes)?);
            }
            total = Some(chunk.total);
        }
    }

    fn stream(&self) -> Result<UnixStream> {
        UnixStream::connect(self.socket())
            .with_context(|| format!("connect to session {}", self.id))
    }

    pub(crate) fn socket(&self) -> PathBuf {
        self.root.join(format!("{}.sock", self.id))
    }
    fn config_path(&self) -> PathBuf {
        self.root.join(format!("{}.server", self.id))
    }

    fn cleanup_files(&self) -> Result<()> {
        storage::remove(&self.socket())?;
        storage::remove(&self.config_path())
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Config {
    pub id: String,
    pub root: PathBuf,
    pub path: Option<PathBuf>,
    pub lifetime: Lifetime,
    pub python: PathBuf,
    pub cwd: PathBuf,
}

impl Config {
    fn new(
        client: &Client,
        path: Option<PathBuf>,
        lifetime: Lifetime,
        python: Option<&Path>,
    ) -> Result<Self> {
        let cwd = if let Some(parent) = path.as_deref().and_then(Path::parent) {
            parent.to_owned()
        } else {
            std::env::current_dir()?
        };
        let python = resolve_python(python, &cwd)?;
        Ok(Self {
            id: client.id.clone(),
            root: client.root.clone(),
            path,
            lifetime,
            python,
            cwd,
        })
    }
}

pub fn resolve_python(python: Option<&Path>, cwd: &Path) -> Result<PathBuf> {
    if let Some(python) = python {
        return require_python(&std::path::absolute(python)?, cwd);
    }
    if let Some(venv) = std::env::var_os("VIRTUAL_ENV") {
        let python = PathBuf::from(venv).join("bin/python");
        if python.is_file() {
            return require_python(&python, cwd);
        }
    }
    let local = cwd.join(".venv/bin/python");
    if local.is_file() {
        return require_python(&local, cwd);
    }
    if let Some(path) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&path) {
            for name in ["python3", "python"] {
                let candidate = directory.join(name);
                if candidate.is_file()
                    && let Ok(path) = require_python(&candidate, cwd)
                {
                    return Ok(path);
                }
            }
        }
    }
    bail!(
        "Python 3.12 or later is required. Select an interpreter or activate a virtual environment."
    )
}

fn require_python(candidate: &Path, cwd: &Path) -> Result<PathBuf> {
    let output = Command::new(candidate)
        .args([
            "-c",
            "import sys; print(sys.executable) if sys.version_info >= (3, 12) else sys.exit(1)",
        ])
        .current_dir(cwd)
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("launch Python at {}", candidate.display()))?;
    ensure!(
        output.status.success(),
        "{} must be Python 3.12 or later",
        candidate.display()
    );
    let path = PathBuf::from(std::str::from_utf8(&output.stdout)?.trim());
    ensure!(
        path.is_absolute() && path.is_file(),
        "{} did not report a usable interpreter",
        candidate.display()
    );
    Ok(path)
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
    validate_id(id)?;
    let client = Client {
        root: root()?,
        id: id.into(),
        actor: "cli".into(),
    };
    let config: Config =
        storage::read_optional(&client.config_path())?.context("missing session configuration")?;
    use std::os::fd::FromRawFd;
    ensure!(
        unsafe { libc::fcntl(3, libc::F_SETFD, libc::FD_CLOEXEC) } >= 0,
        "missing inherited session socket"
    );
    let listener = unsafe { std::os::unix::net::UnixListener::from_raw_fd(3) };
    drop(registry_lock(&client.root)?);
    let result = crate::session::serve(config, listener);
    client.cleanup_files()?;
    result?;
    Ok(true)
}

fn claim_untitled(client: &Client) -> Result<()> {
    let dir = storage::recovery_dir()?;
    let mut candidate = None;
    for entry in fs::read_dir(&dir)? {
        let path = entry?.path();
        let Some(id) = path.file_stem().and_then(|value| value.to_str()) else {
            continue;
        };
        if path.extension().is_none_or(|value| value != "json") || validate_id(id).is_err() {
            continue;
        }
        if UnixStream::connect(client.root.join(format!("{id}.sock"))).is_ok() {
            continue;
        }
        let updated = path.metadata()?.modified()?;
        if candidate.as_ref().is_none_or(|(time, _)| updated > *time) {
            candidate = Some((updated, path));
        }
    }
    if let Some((_, path)) = candidate {
        fs::rename(path, dir.join(format!("{}.json", client.id)))?;
    }
    Ok(())
}

fn validate_id(id: &str) -> Result<()> {
    ensure!(
        id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid session ID"
    );
    Ok(())
}

pub(crate) fn root() -> Result<PathBuf> {
    let root = match std::env::var_os("TURBOBOOK_RUNTIME_DIR") {
        Some(path) => std::path::absolute(path)?,
        None => PathBuf::from(format!("/tmp/turbobook-{}", unsafe { libc::getuid() })),
    };
    storage::private_dir(&root)?;
    Ok(root)
}

pub(crate) fn registry_lock(root: &Path) -> Result<File> {
    storage::lock(&root.join("registry.lock"))
}

pub(crate) fn binding(root: &Path, path: &Path) -> PathBuf {
    root.join(format!(
        "{}.notebook",
        storage::digest(path.as_os_str().as_bytes())
    ))
}

pub(crate) fn write_binding(root: &Path, path: &Path, id: &str) -> Result<()> {
    storage::write_json(&binding(root, path), &id)
}

pub(crate) fn lookup(root: &Path, path: &Path) -> Result<Option<Client>> {
    let Some(id) = storage::read_optional::<String>(&binding(root, path))? else {
        return Ok(None);
    };
    validate_id(&id)?;
    let client = Client {
        root: root.into(),
        id,
        actor: "cli".into(),
    };
    Ok(client.stream().is_ok().then_some(client))
}

fn discover(root: &Path) -> Result<Vec<Client>> {
    let mut clients = vec![];
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "sock")
            && let Some(id) = path.file_stem().and_then(|name| name.to_str())
            && validate_id(id).is_ok()
        {
            let client = Client {
                root: root.into(),
                id: id.into(),
                actor: "cli".into(),
            };
            if client.stream().is_ok() {
                clients.push(client);
            }
        }
    }
    Ok(clients)
}

pub(crate) fn send(stream: &mut impl Write, value: &impl Serialize) -> Result<()> {
    stream.write_all(&encode(value)?)?;
    Ok(())
}

pub(crate) fn encode(value: &impl Serialize) -> Result<Vec<u8>> {
    encode_with_limit(value, MAX_FRAME as usize)
}

pub(crate) fn encode_with_limit(value: &impl Serialize, limit: usize) -> Result<Vec<u8>> {
    let mut frame = FrameBuffer {
        bytes: Vec::new(),
        limit: limit - 1,
    };
    serde_json::to_writer(&mut frame, value)?;
    frame.bytes.push(b'\n');
    Ok(frame.bytes)
}

struct FrameBuffer {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for FrameBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit - self.bytes.len() {
            return Err(io::Error::other("session message is too large"));
        }
        self.bytes.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn receive<T: DeserializeOwned>(stream: &mut impl BufRead) -> Result<Option<T>> {
    receive_with_limit(stream, MAX_FRAME)
}

fn receive_with_limit<T: DeserializeOwned>(
    stream: &mut impl BufRead,
    limit: u64,
) -> Result<Option<T>> {
    let mut bytes = vec![];
    let count = stream.take(limit).read_until(b'\n', &mut bytes)?;
    if count == 0 {
        return Ok(None);
    }
    ensure!(
        bytes.last() == Some(&b'\n'),
        "incomplete or oversized session message"
    );
    Ok(Some(serde_json::from_slice(&bytes)?))
}

pub fn wait_for_run(client: &Client, id: &str) -> Result<(Run, Option<Pause>)> {
    wait_for_run_reply(client, Request::WaitState { id: id.into() }, |reply| {
        let Reply::WaitState { run, pause } = reply else {
            bail!("invalid run reply");
        };
        Ok((run.outcome, run, pause))
    })
}

pub fn wait_for_run_status(client: &Client, id: &str) -> Result<(RunStatus, Option<Pause>)> {
    wait_for_run_reply(client, Request::WaitRunState { id: id.into() }, |reply| {
        let Reply::RunState { run, pause } = reply else {
            bail!("invalid run metadata reply");
        };
        Ok((run.outcome, run, pause))
    })
}

fn wait_for_run_reply<T>(
    client: &Client,
    request: Request,
    decode: impl Fn(Reply) -> Result<(Option<Outcome>, T, Option<Pause>)>,
) -> Result<(T, Option<Pause>)> {
    loop {
        let (outcome, run, pause) = decode(client.call(request.clone())?.checked()?)?;
        if outcome.is_some() || pause.is_some() {
            return Ok((run, pause));
        }
        thread::sleep(Duration::from_millis(35));
    }
}

pub fn wait_for_event(client: &Client, after: u64, timeout: Duration) -> Result<Vec<Event>> {
    let deadline = Instant::now() + timeout;
    loop {
        let Reply::Events(events) = client.call(Request::Events { after })?.checked()? else {
            bail!("invalid events reply");
        };
        if !events.is_empty() || Instant::now() >= deadline {
            return Ok(events);
        }
        thread::sleep(Duration::from_millis(50));
    }
}
