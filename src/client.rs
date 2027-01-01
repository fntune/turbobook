use crate::{
    hosting::{HostSession, SshConnection, SshTransport},
    ipc::{self, Config, cleanup_session_files, compact_sockets, config_path, validate_id},
    protocol::*,
    storage,
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::{
    fs,
    io::{self, BufReader, Read},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

pub(crate) use crate::ipc::{
    binding, encode, encode_with_limit, encoded_size, receive, receive_with_limit, registry_lock,
    root, send, session_socket, write_binding,
};
pub use crate::python::{
    DiscoveredPython, discover_pythons, find_python_candidate, resolve_python,
};

#[derive(Clone)]
pub struct Client {
    root: PathBuf,
    id: String,
    actor: String,
    remote: Option<Arc<SshTransport>>,
    host_directory: Option<PathBuf>,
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

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<()> {
        self.reader.get_ref().set_read_timeout(timeout)?;
        Ok(())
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

pub fn record_recent(path: &Path) -> Result<()> {
    storage::add_recent(&storage::absolute(path)?)
}

/// Atomically rewrite matching paths in `native-recent.json` under the bounded
/// `native-recent.lock`, deduplicating while preserving recency order.
pub fn rewrite_recent_atomic(replacements: &[(PathBuf, PathBuf)]) -> Result<bool> {
    storage::rewrite_recent_atomic(replacements)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DriveSyncMode {
    Push {
        force: bool,
    },
    Pull {
        discard_local: bool,
        expected_revision: Option<u64>,
        expected_draft_generation: Option<u64>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DriveSyncRequest {
    pub mode: DriveSyncMode,
    pub expected_file_id: Option<String>,
    pub operation_id: Option<String>,
}

impl DriveSyncRequest {
    pub fn push(force: bool) -> Self {
        Self {
            mode: DriveSyncMode::Push { force },
            expected_file_id: None,
            operation_id: None,
        }
    }

    pub fn pull(discard_local: bool) -> Self {
        Self {
            mode: DriveSyncMode::Pull {
                discard_local,
                expected_revision: None,
                expected_draft_generation: None,
            },
            expected_file_id: None,
            operation_id: None,
        }
    }
}

impl Client {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn open(path: Option<&Path>, lifetime: Lifetime, python: Option<&Path>) -> Result<Self> {
        Self::open_with_executable(path, lifetime, python, &std::env::current_exe()?)
    }

    /// Open a persistent notebook on the SSH host.
    pub fn open_remote(
        connection: &SshConnection,
        path: Option<&Path>,
        python: Option<&Path>,
    ) -> Result<Self> {
        let remote = Arc::new(SshTransport::new(connection.clone())?);
        let session = remote.open(path, python)?;
        Self::with_remote(remote, session)
    }

    /// Reconnect to the specified session using its host-local identifier.
    pub fn connect_remote(connection: &SshConnection, id: &str) -> Result<Self> {
        let remote = Arc::new(SshTransport::new(connection.clone())?);
        let session = remote.describe(id)?;
        ensure!(session.id == id, "SSH host returned a different session");
        Self::with_remote(remote, session)
    }

    fn with_remote(remote: Arc<SshTransport>, session: HostSession) -> Result<Self> {
        validate_id(&session.id)?;
        Ok(Self {
            root: PathBuf::new(),
            id: session.id,
            actor: "cli".into(),
            remote: Some(remote),
            host_directory: Some(session.directory),
        })
    }

    pub fn remote_connection(&self) -> Option<&SshConnection> {
        self.remote.as_ref().map(|remote| remote.connection())
    }

    /// Directory where the notebook worker starts.
    pub fn directory(&self) -> Result<PathBuf> {
        if let Some(directory) = &self.host_directory {
            return Ok(directory.clone());
        }
        let config: Config = storage::read_optional(&self.config_path())?
            .context("missing session configuration")?;
        Ok(config.cwd)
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
            remote: None,
            host_directory: None,
        };
        let config = Config::new(
            client.id.clone(),
            client.root.clone(),
            absolute,
            lifetime,
            python,
        )?;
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
                remote: None,
                host_directory: None,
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

    #[doc(hidden)]
    pub fn connect_in(root: PathBuf, id: &str) -> Result<Self> {
        validate_id(id)?;
        let client = Self {
            root,
            id: id.into(),
            actor: "cli".into(),
            remote: None,
            host_directory: None,
        };
        ensure!(client.stream().is_ok(), "session {id} is unavailable");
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

    pub fn status(&self) -> Result<SessionStatus> {
        let Reply::Status(status) = self.call(Request::Status)?.checked()? else {
            bail!("invalid status reply");
        };
        Ok(status)
    }

    pub fn attach(&self) -> Result<Attachment> {
        self.attach_with(Request::Attach)
    }

    pub fn attach_as(&self, kind: ActorKind) -> Result<Attachment> {
        self.attach_with(Request::AttachAs { kind })
    }

    fn attach_with(&self, request: Request) -> Result<Attachment> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        self.attach_named(request, id)
    }

    // The same editor owns its pending draft when the SSH channel reconnects.
    pub fn reattach_as(&self, kind: ActorKind) -> Result<Attachment> {
        self.attach_named(Request::AttachAs { kind }, self.actor.clone())
    }

    fn attach_named(&self, request: Request, id: String) -> Result<Attachment> {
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

    pub fn split_cell(
        &self,
        id: String,
        offset: usize,
        expected_revision: Option<u64>,
    ) -> Result<Cell> {
        let Reply::Cell(cell) = self
            .call(Request::SplitCell {
                id,
                offset,
                expected_revision,
            })?
            .checked()?
        else {
            bail!("invalid split cell reply");
        };
        Ok(cell)
    }

    pub fn merge_cells(&self, id: String, expected_revision: Option<u64>) -> Result<Cell> {
        let Reply::Cell(cell) = self
            .call(Request::MergeCells {
                id,
                expected_revision,
            })?
            .checked()?
        else {
            bail!("invalid merge cells reply");
        };
        Ok(cell)
    }

    pub fn set_cell_collapsed(
        &self,
        id: String,
        collapsed: Option<bool>,
        output_collapsed: Option<bool>,
    ) -> Result<Cell> {
        let Reply::Cell(cell) = self
            .call(Request::SetCellCollapsed {
                id,
                collapsed,
                output_collapsed,
            })?
            .checked()?
        else {
            bail!("invalid set cell collapsed reply");
        };
        Ok(cell)
    }

    pub fn set_sql_meta(
        &self,
        id: String,
        connection: Option<String>,
        into: Option<String>,
    ) -> Result<Cell> {
        self.set_sql_meta_at_revision(id, connection, into, None)
    }

    pub fn set_sql_meta_at_revision(
        &self,
        id: String,
        connection: Option<String>,
        into: Option<String>,
        expected_revision: Option<u64>,
    ) -> Result<Cell> {
        let Reply::Cell(cell) = self
            .call(Request::SetSqlMeta {
                id,
                connection,
                into,
                expected_revision,
            })?
            .checked()?
        else {
            bail!("invalid set sql meta reply");
        };
        Ok(cell)
    }

    pub fn get_run_state(&self, id: String) -> Result<(RunStatus, Option<Pause>)> {
        let Reply::RunState { run, pause } = self.call(Request::GetRunState { id })?.checked()?
        else {
            bail!("invalid get run state reply");
        };
        Ok((run, pause))
    }

    pub fn get_review(&self, id: String) -> Result<crate::guided::Review> {
        let Reply::Review(review) = self.call(Request::GetReview { id })?.checked()? else {
            bail!("invalid get review reply");
        };
        Ok(review)
    }

    pub fn undo_structure(&self) -> Result<Snapshot> {
        let Reply::Snapshot(snapshot) = self.call(Request::UndoStructure)?.checked()? else {
            bail!("invalid undo structure reply");
        };
        Ok(snapshot)
    }

    pub fn redo_structure(&self) -> Result<Snapshot> {
        let Reply::Snapshot(snapshot) = self.call(Request::RedoStructure)?.checked()? else {
            bail!("invalid redo structure reply");
        };
        Ok(snapshot)
    }

    pub fn restart_and_run_all(&self) -> Result<Vec<Run>> {
        let Reply::Runs(runs) = self.call(Request::RestartAndRunAll)?.checked()? else {
            bail!("invalid restart and run all reply");
        };
        Ok(runs)
    }

    pub fn variables(&self) -> Result<Vec<VarInfo>> {
        let Reply::Variables(vars) = self.call(Request::Variables)?.checked()? else {
            bail!("invalid variables reply");
        };
        Ok(vars)
    }

    pub fn connections(&self) -> Result<Vec<ConnectionSummary>> {
        let Reply::Connections(conns) = self.call(Request::Connections)?.checked()? else {
            bail!("invalid connections reply");
        };
        Ok(conns)
    }

    pub fn introspect_schema(
        &self,
        connection: String,
        refresh: bool,
    ) -> Result<crate::connections::SchemaCache> {
        let Reply::Schema(schema) = self
            .call(Request::IntrospectSchema {
                connection,
                refresh,
            })?
            .checked()?
        else {
            bail!("invalid schema reply");
        };
        Ok(schema)
    }

    pub fn complete(&self, cell: String, line: usize, col: usize) -> Result<Vec<CompletionItem>> {
        let Reply::Completions(items) = self
            .call(Request::Complete {
                cell,
                line,
                col,
                source: None,
            })?
            .checked()?
        else {
            bail!("invalid completions reply");
        };
        Ok(items)
    }

    pub fn stdin_reply(&self, run: String, text: String) -> Result<()> {
        let Reply::Ok = self
            .call(Request::StdinReply {
                run,
                text,
                sequence: None,
            })?
            .checked()?
        else {
            bail!("invalid stdin reply");
        };
        Ok(())
    }

    pub fn stdin_reply_with_sequence(
        &self,
        run: String,
        text: String,
        sequence: u64,
    ) -> Result<()> {
        let Reply::Ok = self
            .call(Request::StdinReply {
                run,
                text,
                sequence: Some(sequence),
            })?
            .checked()?
        else {
            bail!("invalid stdin reply");
        };
        Ok(())
    }

    pub fn widget_update(&self, widget_id: String, value: serde_json::Value) -> Result<()> {
        let Reply::Ok = self
            .call(Request::WidgetUpdate {
                widget_id,
                value,
                client_id: None,
                sequence: None,
                kernel_generation: None,
            })?
            .checked()?
        else {
            bail!("invalid widget update reply");
        };
        Ok(())
    }

    pub fn switch_backend(&self, mut target: crate::colab::KernelTarget) -> Result<Snapshot> {
        if self.remote.is_none()
            && let crate::colab::KernelTarget::Local {
                python: Some(ref mut path),
            } = target
        {
            *path = std::path::absolute(&*path)?;
        }
        let Reply::Snapshot(snapshot) = self.call(Request::SwitchBackend { target })?.checked()?
        else {
            bail!("invalid switch backend reply");
        };
        Ok(snapshot)
    }

    /// List runtimes using the session host's Colab credentials.
    pub fn colab_runtimes(&self, python: Option<&Path>) -> Result<Vec<crate::colab::ColabRuntime>> {
        if let Some(host) = &self.remote {
            return host.colab_runtimes(python);
        }
        crate::colab::list_runtimes(python)
    }

    /// Terminate a runtime using the session host's Colab credentials.
    pub fn stop_colab_runtime(&self, python: Option<&Path>, runtime: &str) -> Result<String> {
        if let Some(host) = &self.remote {
            return host.stop_colab(python, runtime);
        }
        crate::colab::delete_runtime(python, runtime)
    }

    pub fn colab_upload(
        &self,
        local_path: PathBuf,
        remote_path: String,
    ) -> Result<crate::colab::ColabTransferReport> {
        if let Some(host) = &self.remote {
            return host.upload_to_colab(&self.id, &local_path, remote_path);
        }
        let local_path = std::path::absolute(&local_path)?;
        let Reply::ColabTransfer(report) = self
            .call(Request::ColabUpload {
                local_path,
                remote_path,
            })?
            .checked()?
        else {
            bail!("invalid colab upload reply");
        };
        Ok(report)
    }

    pub fn colab_download(
        &self,
        remote_path: String,
        local_path: PathBuf,
    ) -> Result<crate::colab::ColabTransferReport> {
        if let Some(host) = &self.remote {
            return host.download_from_colab(&self.id, remote_path, &local_path);
        }
        let local_path = std::path::absolute(&local_path)?;
        let Reply::ColabTransfer(report) = self
            .call(Request::ColabDownload {
                remote_path,
                local_path,
            })?
            .checked()?
        else {
            bail!("invalid colab download reply");
        };
        Ok(report)
    }

    pub fn drive_sync(&self, request: DriveSyncRequest) -> Result<crate::drive::DriveSyncOutcome> {
        let (force, pull, discard_local, expected_revision, expected_draft_generation) =
            match request.mode {
                DriveSyncMode::Push { force } => (force, false, false, None, None),
                DriveSyncMode::Pull {
                    discard_local,
                    expected_revision,
                    expected_draft_generation,
                } => (
                    false,
                    true,
                    discard_local,
                    expected_revision,
                    expected_draft_generation,
                ),
            };
        let Reply::DriveSynced(outcome) = self
            .call(Request::DriveSync {
                force,
                pull,
                discard_local,
                expected_revision,
                expected_draft_generation,
                expected_file_id: request.expected_file_id,
                operation_id: request.operation_id,
            })?
            .checked()?
        else {
            bail!("invalid drive sync reply");
        };
        Ok(outcome)
    }

    pub(crate) fn stream(&self) -> Result<UnixStream> {
        if let Some(remote) = &self.remote {
            return remote.stream(&self.id);
        }
        UnixStream::connect(self.socket())
            .with_context(|| format!("connect to session {}", self.id))
    }

    pub(crate) fn socket(&self) -> PathBuf {
        session_socket(&self.root, &self.id)
    }
    fn config_path(&self) -> PathBuf {
        config_path(&self.root, &self.id)
    }

    fn cleanup_files(&self) -> Result<()> {
        cleanup_session_files(&self.root, &self.id)
    }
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
        if UnixStream::connect(session_socket(&client.root, id)).is_ok() {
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

pub(crate) fn lookup(root: &Path, path: &Path) -> Result<Option<Client>> {
    Ok(ipc::lookup_live_session_id(root, path)?.map(|id| Client {
        root: root.into(),
        id,
        actor: "cli".into(),
        remote: None,
        host_directory: None,
    }))
}

fn discover(root: &Path) -> Result<Vec<Client>> {
    let mut clients = vec![];
    // The server configuration keeps the full session ID even for compact sockets.
    let extension = if compact_sockets(root) {
        "server"
    } else {
        "sock"
    };
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == extension)
            && let Some(id) = path.file_stem().and_then(|name| name.to_str())
            && validate_id(id).is_ok()
        {
            let client = Client {
                root: root.into(),
                id: id.into(),
                actor: "cli".into(),
                remote: None,
                host_directory: None,
            };
            if client.stream().is_ok() {
                clients.push(client);
            }
        }
    }
    Ok(clients)
}

fn pause_for_run(run: &RunState, pause: Option<&Pause>) -> Option<Pause> {
    pause
        .filter(|pause| run.outcome.is_none() || pause.run == run.id)
        .cloned()
}

fn is_timeout(error: &anyhow::Error) -> bool {
    error.downcast_ref::<io::Error>().is_some_and(|error| {
        matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        )
    })
}

fn wait_for_run_state(client: &Client, id: &str) -> Result<(RunState, Option<Pause>)> {
    let mut subscription = client.subscribe(None)?;
    wait_for_run_state_on(&mut subscription, id)
}

fn wait_for_run_state_on(
    subscription: &mut SessionSubscription,
    id: &str,
) -> Result<(RunState, Option<Pause>)> {
    let Some(StreamFrame::Projection(projection)) = subscription.recv()? else {
        bail!("session ended before returning initial state");
    };
    let mut current_run = projection
        .runs
        .into_iter()
        .find(|run| run.id == id)
        .ok_or_else(|| SessionRefusal {
            cause: Some(ErrorCause::NotFound),
            code: "not_found".into(),
            message: "run not found".into(),
        })?;
    let mut current_pause = projection.state.pause;
    if current_run.outcome.is_some()
        || pause_for_run(&current_run, current_pause.as_ref()).is_some()
    {
        let pause = pause_for_run(&current_run, current_pause.as_ref());
        return Ok((current_run, pause));
    }
    while let Some(frame) = subscription.recv()? {
        match frame {
            StreamFrame::Projection(projection) => {
                current_pause = projection.state.pause;
                if let Some(run) = projection.runs.into_iter().find(|run| run.id == id) {
                    current_run = run;
                } else {
                    return Err(SessionRefusal {
                        cause: Some(ErrorCause::NotFound),
                        code: "not_found".into(),
                        message: "run not found".into(),
                    }
                    .into());
                }
            }
            StreamFrame::Change(change) => {
                let SessionChange { state, run, .. } = *change;
                if let Some(state) = state {
                    current_pause = state.pause;
                }
                match run {
                    Some(RunChange::Upsert { run }) if run.id == id => {
                        current_run = run;
                    }
                    Some(RunChange::Output {
                        id: run_id,
                        outputs,
                    }) if run_id == id => {
                        current_run.outputs = outputs;
                    }
                    _ => {}
                }
            }
            StreamFrame::Resumed(_) => {}
        }
        if current_run.outcome.is_some()
            || pause_for_run(&current_run, current_pause.as_ref()).is_some()
        {
            let pause = pause_for_run(&current_run, current_pause.as_ref());
            return Ok((current_run, pause));
        }
    }
    bail!("session ended before run finished")
}

pub fn wait_for_run(client: &Client, id: &str) -> Result<(Run, Option<Pause>)> {
    let (_, pause) = wait_for_run_state(client, id)?;
    let Reply::Run(run) = client.call(Request::GetRun { id: id.into() })?.checked()? else {
        bail!("invalid run reply");
    };
    Ok((run, pause))
}

pub fn wait_for_run_status(client: &Client, id: &str) -> Result<(RunStatus, Option<Pause>)> {
    let (run, pause) = wait_for_run_state(client, id)?;
    Ok((
        RunStatus {
            id: run.id,
            cell: run.cell,
            revision: run.revision,
            actor: run.actor.id,
            started: run.started,
            outcome: run.outcome,
            outputs: run.outputs,
        },
        pause,
    ))
}

fn wait_for_runs_on(
    subscription: &mut SessionSubscription,
    ids: &[String],
) -> Result<Option<Pause>> {
    let Some(StreamFrame::Projection(projection)) = subscription.recv()? else {
        bail!("session ended before returning initial state");
    };
    let mut tracked = std::collections::HashMap::with_capacity(ids.len());
    for run in projection.runs {
        if ids.iter().any(|id| id == &run.id) {
            tracked.insert(run.id.clone(), run);
        }
    }
    for id in ids {
        if !tracked.contains_key(id) {
            return Err(SessionRefusal {
                cause: Some(ErrorCause::NotFound),
                code: "not_found".into(),
                message: "run not found".into(),
            }
            .into());
        }
    }
    let mut current_pause = projection.state.pause;
    let relevant_pause = |tracked: &std::collections::HashMap<String, RunState>,
                          pause: Option<&Pause>| {
        pause
            .filter(|pause| {
                ids.iter().any(|id| {
                    tracked
                        .get(id)
                        .is_some_and(|run| run.outcome.is_none() || pause.run == run.id)
                })
            })
            .cloned()
    };
    let is_settled = |tracked: &std::collections::HashMap<String, RunState>,
                      pause: Option<&Pause>| {
        ids.iter()
            .all(|id| tracked.get(id).is_some_and(|run| run.outcome.is_some()))
            || relevant_pause(tracked, pause).is_some()
    };
    if !is_settled(&tracked, current_pause.as_ref()) {
        while let Some(frame) = subscription.recv()? {
            match frame {
                StreamFrame::Projection(projection) => {
                    current_pause = projection.state.pause;
                    let mut seen = std::collections::HashSet::with_capacity(ids.len());
                    for run in projection.runs {
                        if tracked.contains_key(&run.id) {
                            seen.insert(run.id.clone());
                            tracked.insert(run.id.clone(), run);
                        }
                    }
                    for id in ids {
                        if !seen.contains(id)
                            && tracked.get(id).is_some_and(|run| run.outcome.is_none())
                        {
                            return Err(SessionRefusal {
                                cause: Some(ErrorCause::NotFound),
                                code: "not_found".into(),
                                message: "run not found".into(),
                            }
                            .into());
                        }
                    }
                }
                StreamFrame::Change(change) => {
                    let SessionChange { state, run, .. } = *change;
                    if let Some(state) = state {
                        current_pause = state.pause;
                    }
                    match run {
                        Some(RunChange::Upsert { run }) if tracked.contains_key(&run.id) => {
                            tracked.insert(run.id.clone(), run);
                        }
                        Some(RunChange::Output { id, outputs }) => {
                            if let Some(run) = tracked.get_mut(&id) {
                                run.outputs = outputs;
                            }
                        }
                        _ => {}
                    }
                }
                StreamFrame::Resumed(_) => {}
            }
            if is_settled(&tracked, current_pause.as_ref()) {
                break;
            }
        }
        if !is_settled(&tracked, current_pause.as_ref()) {
            bail!("session ended before runs finished");
        }
    }
    Ok(relevant_pause(&tracked, current_pause.as_ref()))
}

pub fn wait_for_runs(client: &Client, ids: &[String]) -> Result<(Vec<Run>, Option<Pause>)> {
    if ids.is_empty() {
        return Ok((Vec::new(), None));
    }
    let mut subscription = client.subscribe(None)?;
    let pause = wait_for_runs_on(&mut subscription, ids)?;
    drop(subscription);
    let mut runs = Vec::with_capacity(ids.len());
    for id in ids {
        let Reply::Run(run) = client.call(Request::GetRun { id: id.clone() })?.checked()? else {
            bail!("invalid run reply");
        };
        runs.push(run);
    }
    Ok((runs, pause))
}

pub fn wait_for_event(client: &Client, after: u64, timeout: Duration) -> Result<Vec<Event>> {
    let Reply::Events(events) = client.call(Request::Events { after })?.checked()? else {
        bail!("invalid events reply");
    };
    if !events.is_empty() || timeout.is_zero() {
        return Ok(events);
    }
    let deadline = Instant::now() + timeout;
    let mut subscription = client.subscribe(Some(Cursor {
        session: client.id().into(),
        sequence: after,
    }))?;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if remaining.is_zero() {
            break;
        }
        subscription.set_read_timeout(Some(remaining))?;
        match subscription.recv() {
            Ok(Some(StreamFrame::Resumed(_))) => continue,
            Ok(Some(StreamFrame::Projection(projection)))
                if projection.cursor.sequence <= after =>
            {
                continue;
            }
            Ok(Some(StreamFrame::Projection(_))) | Ok(Some(StreamFrame::Change(_))) => break,
            Ok(None) => break,
            Err(error) if is_timeout(&error) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        }
    }
    drop(subscription);
    let Reply::Events(events) = client.call(Request::Events { after })?.checked()? else {
        bail!("invalid events reply");
    };
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn long_container_paths_support_session_discovery_and_cleanup() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let root = tmp
            .path()
            .join("a".repeat(87 - tmp.path().as_os_str().len()));
        storage::private_dir(&root)?;
        let id = uuid::Uuid::new_v4().simple().to_string();
        let socket = session_socket(&root, &id);
        let _listener = std::os::unix::net::UnixListener::bind(&socket)?;
        storage::write_json(&root.join(format!("{id}.server")), &id)?;
        let clients = discover(&root)?;
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].id(), id);
        clients[0].cleanup_files()?;
        assert!(!socket.exists());
        assert!(discover(&root)?.is_empty());
        Ok(())
    }

    #[test]
    fn replacement_projection_missing_unfinished_run_returns_not_found() -> Result<()> {
        let state = SessionState {
            path: None,
            lifetime: Lifetime::Headless,
            python: PathBuf::new(),
            revision: 1,
            saved_revision: 1,
            active: Some("r1".into()),
            pending: vec![],
            pause: None,
            drafts: vec![],
            editor_count: 0,
            recovery_available: false,
            recovered_drafts: vec![],
            unknown_runs: vec![],
            stdin_prompt: None,
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            backend: crate::colab::KernelBackend::Local,
            drive: None,
            draft_generation: 0,
            kernel_generation: 0,
            drive_sync_in_flight: false,
            drive_sync_operation_id: None,
            last_drive_pull_outcome: None,
        };
        let initial = SubscriptionFrame::Projection(Box::new(Projection {
            cursor: Cursor {
                session: "s".into(),
                sequence: 1,
            },
            state: state.clone(),
            cells: vec![],
            runs: vec![RunState {
                id: "r1".into(),
                cell: None,
                revision: None,
                source: "1".into(),
                actor: Actor {
                    id: "cli".into(),
                    kind: ActorKind::Cli,
                },
                started: true,
                outcome: None,
                outputs: OutputRange {
                    owner: OutputOwner::Run { id: "r1".into() },
                    count: 0,
                },
                duration_ms: None,
                kernel_generation: None,
            }],
        }));
        let replacement = SubscriptionFrame::Projection(Box::new(Projection {
            cursor: Cursor {
                session: "s".into(),
                sequence: 2,
            },
            state: SessionState {
                active: None,
                ..state
            },
            cells: vec![],
            runs: vec![],
        }));

        // Single-run waiter
        {
            let (reader, mut writer) = UnixStream::pair()?;
            send(&mut writer, &initial)?;
            send(&mut writer, &replacement)?;
            let mut sub = SessionSubscription::from_stream(reader);
            let err = wait_for_run_state_on(&mut sub, "r1").unwrap_err();
            let refusal = err.downcast_ref::<SessionRefusal>().expect("refusal");
            assert_eq!(refusal.code, "not_found");
        }

        // Batch-run waiter
        {
            let (reader, mut writer) = UnixStream::pair()?;
            send(&mut writer, &initial)?;
            send(&mut writer, &replacement)?;
            let mut sub = SessionSubscription::from_stream(reader);
            let err = wait_for_runs_on(&mut sub, &["r1".into()]).unwrap_err();
            let refusal = err.downcast_ref::<SessionRefusal>().expect("refusal");
            assert_eq!(refusal.code, "not_found");
            assert_eq!(refusal.cause, Some(ErrorCause::NotFound));
        }
        Ok(())
    }
}
