use crate::{
    hosting::{HostSession, SshConnection, SshTransport},
    protocol::*,
    storage,
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{ffi::OsStrExt, net::UnixStream, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const MAX_FRAME: u64 = 64 * 1024 * 1024;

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

    pub fn drive_sync(&self, force: bool, pull: bool) -> Result<crate::drive::DriveSyncOutcome> {
        self.drive_sync_with_options(force, pull, false)
    }

    pub fn drive_sync_with_options(
        &self,
        force: bool,
        pull: bool,
        discard_local: bool,
    ) -> Result<crate::drive::DriveSyncOutcome> {
        self.drive_sync_with_expectations(force, pull, discard_local, None, None)
    }

    pub fn drive_sync_with_expectations(
        &self,
        force: bool,
        pull: bool,
        discard_local: bool,
        expected_revision: Option<u64>,
        expected_draft_generation: Option<u64>,
    ) -> Result<crate::drive::DriveSyncOutcome> {
        self.drive_sync_with_expected_file_id(
            force,
            pull,
            discard_local,
            expected_revision,
            expected_draft_generation,
            None,
        )
    }

    pub fn drive_sync_with_expected_file_id(
        &self,
        force: bool,
        pull: bool,
        discard_local: bool,
        expected_revision: Option<u64>,
        expected_draft_generation: Option<u64>,
        expected_file_id: Option<String>,
    ) -> Result<crate::drive::DriveSyncOutcome> {
        self.drive_sync_with_operation_id(
            force,
            pull,
            discard_local,
            expected_revision,
            expected_draft_generation,
            expected_file_id,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn drive_sync_with_operation_id(
        &self,
        force: bool,
        pull: bool,
        discard_local: bool,
        expected_revision: Option<u64>,
        expected_draft_generation: Option<u64>,
        expected_file_id: Option<String>,
        operation_id: Option<String>,
    ) -> Result<crate::drive::DriveSyncOutcome> {
        let Reply::DriveSynced(outcome) = self
            .call(Request::DriveSync {
                force,
                pull,
                discard_local,
                expected_revision,
                expected_draft_generation,
                expected_file_id,
                operation_id,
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
    #[serde(default)]
    pub explicit_python: Option<PathBuf>,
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
            default_cwd()?
        };
        let explicit_python = python.map(std::path::absolute).transpose()?;
        let python = find_python_candidate(explicit_python.as_deref(), &cwd).unwrap_or_default();
        Ok(Self {
            id: client.id.clone(),
            root: client.root.clone(),
            path,
            lifetime,
            explicit_python,
            python,
            cwd,
        })
    }
}

fn default_cwd() -> Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    if cwd == Path::new("/")
        && let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
        && home.is_dir()
    {
        return Ok(home);
    }
    Ok(cwd)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredPython {
    pub path: PathBuf,
    pub version: String,
    pub label: String,
}

fn resolve_relative(path: &Path, base: &Path) -> Result<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    Ok(std::path::absolute(joined)?)
}

fn parse_version_tuple(raw: &str) -> Option<(u32, u32, u32)> {
    let mut parts = raw.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next()?.parse().ok()?;
    let patch: u32 = match parts.next() {
        Some(part) => part.parse().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn parse_embedded_python_version(name: &str) -> Option<(u32, u32, u32)> {
    if let Some(version) = parse_version_tuple(name) {
        return Some(version);
    }
    for segment in name.split(['-', '_']) {
        if let Some(version) = parse_version_tuple(segment) {
            return Some(version);
        }
    }
    None
}

fn is_system_bin(dir: &Path) -> bool {
    dir == Path::new("/usr/bin") || dir == Path::new("/bin")
}

fn push_candidate(out: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>, candidate: PathBuf) {
    if candidate.is_file() && seen.insert(candidate.clone()) {
        out.push(candidate);
    }
}

fn push_versioned_bins(out: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>, dir: &Path) {
    push_candidate(out, seen, dir.join("python3"));
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut versioned: Vec<(u32, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(rest) = name.strip_prefix("python3.") else {
            continue;
        };
        if !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
            && let Ok(minor) = rest.parse::<u32>()
            && minor >= 12
        {
            versioned.push((minor, entry.path()));
        }
    }
    versioned.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    for (_, path) in versioned {
        push_candidate(out, seen, path);
    }
}

type VersionedEntry = (Option<(u32, u32, u32)>, String, PathBuf);

fn push_versioned_subdirs(
    out: &mut Vec<PathBuf>,
    seen: &mut HashSet<PathBuf>,
    root: &Path,
    rel_python: &str,
) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut found: Vec<VersionedEntry> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "Current" || name.starts_with('.') {
            continue;
        }
        let version = parse_embedded_python_version(&name);
        if let Some((major, minor, _)) = version
            && (major < 3 || (major == 3 && minor < 12))
        {
            continue;
        }
        let candidate = entry.path().join(rel_python);
        if candidate.is_file() {
            found.push((version, name, candidate));
        }
    }
    found.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    for (_, _, candidate) in found {
        push_candidate(out, seen, candidate);
    }
}

fn python_candidates_with_env(
    cwd: &Path,
    virtual_env: Option<&Path>,
    path_var: Option<&std::ffi::OsStr>,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if let Some(venv) = virtual_env {
        push_candidate(&mut out, &mut seen, venv.join("bin/python"));
        push_candidate(&mut out, &mut seen, venv.join("bin/python3"));
    }

    // Check project virtualenvs at cwd first, then walk up parent project folders.
    for (depth, dir) in cwd.ancestors().enumerate() {
        if depth > 0
            && (dir == Path::new("/")
                || dir == Path::new("/tmp")
                || dir == Path::new("/private/tmp")
                || home.is_some_and(|h| dir == h))
        {
            break;
        }
        for venv_dir in [".venv", "venv"] {
            push_candidate(&mut out, &mut seen, dir.join(venv_dir).join("bin/python"));
            push_candidate(&mut out, &mut seen, dir.join(venv_dir).join("bin/python3"));
        }
    }

    let mut deferred_system = Vec::new();
    if let Some(path) = path_var {
        for directory in std::env::split_paths(path) {
            if is_system_bin(&directory) {
                deferred_system.push(directory);
                continue;
            }
            for name in ["python3", "python"] {
                push_candidate(&mut out, &mut seen, directory.join(name));
            }
        }
    }

    // Well-known macOS & Unix Python locations (essential when launched from Finder/Spotlight
    // with minimal PATH=/usr/bin:/bin:/usr/sbin:/sbin).
    if let Some(home) = home {
        for rel in [
            ".pyenv/shims/python3",
            ".local/share/mise/shims/python3",
            ".mise/shims/python3",
            ".asdf/shims/python3",
        ] {
            push_candidate(&mut out, &mut seen, home.join(rel));
        }
    }

    for dir in [Path::new("/opt/homebrew/bin"), Path::new("/usr/local/bin")] {
        push_versioned_bins(&mut out, &mut seen, dir);
    }
    if let Some(home) = home {
        push_versioned_bins(&mut out, &mut seen, &home.join(".local/bin"));
        push_versioned_subdirs(
            &mut out,
            &mut seen,
            &home.join(".pyenv/versions"),
            "bin/python3",
        );
        push_versioned_subdirs(
            &mut out,
            &mut seen,
            &home.join(".local/share/uv/python"),
            "bin/python3",
        );
        push_versioned_subdirs(
            &mut out,
            &mut seen,
            &home.join("Library/Application Support/uv/python"),
            "bin/python3",
        );
    }

    push_versioned_subdirs(
        &mut out,
        &mut seen,
        Path::new("/Library/Frameworks/Python.framework/Versions"),
        "bin/python3",
    );

    if let Some(home) = home {
        for rel in [
            "miniforge3/bin/python3",
            "mambaforge/bin/python3",
            "miniconda3/bin/python3",
            "anaconda3/bin/python3",
            "micromamba/bin/python3",
        ] {
            push_candidate(&mut out, &mut seen, home.join(rel));
        }
    }
    for path in [
        "/opt/homebrew/Caskroom/miniforge/base/bin/python3",
        "/opt/homebrew/Caskroom/miniconda/base/bin/python3",
        "/opt/miniconda3/bin/python3",
        "/opt/anaconda3/bin/python3",
    ] {
        push_candidate(&mut out, &mut seen, PathBuf::from(path));
    }

    // System bins come last: avoids Apple's /usr/bin/python3 (3.9) shadowing Homebrew/pyenv/uv
    // on macOS while keeping Linux /usr/bin/python3 (3.12+) working seamlessly.
    if deferred_system.is_empty() {
        deferred_system.push(PathBuf::from("/usr/bin"));
    }
    for directory in deferred_system {
        for name in ["python3", "python"] {
            push_candidate(&mut out, &mut seen, directory.join(name));
        }
    }

    out
}

#[cfg(any(test, all(target_os = "macos", feature = "mac-app-store")))]
fn bundled_python(executable: &Path) -> Option<PathBuf> {
    let parent = executable.parent()?;
    let contents = parent.parent()?;
    if !contents.ends_with("Contents")
        || !(parent.ends_with("MacOS") || parent.ends_with("Helpers"))
    {
        return None;
    }
    Some(contents.join("Helpers/python3.13"))
}

fn python_candidates(cwd: &Path) -> Vec<PathBuf> {
    // A Store app must start with a working runtime even on a Mac without Python.
    #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
    if let Ok(executable) = std::env::current_exe()
        && let Some(python) = bundled_python(&executable)
    {
        return vec![python];
    }
    let virtual_env = std::env::var_os("VIRTUAL_ENV").map(PathBuf::from);
    let path_var = std::env::var_os("PATH");
    let home = std::env::var_os("HOME").map(PathBuf::from);
    python_candidates_with_env(
        cwd,
        virtual_env.as_deref(),
        path_var.as_deref(),
        home.as_deref(),
    )
}

pub fn find_python_candidate(python: Option<&Path>, cwd: &Path) -> Option<PathBuf> {
    if let Some(python) = python {
        return resolve_relative(python, cwd).ok();
    }
    python_candidates(cwd).into_iter().next()
}

pub fn resolve_python(python: Option<&Path>, cwd: &Path) -> Result<PathBuf> {
    let (_, path) = resolve_python_with_version(python, cwd)?;
    Ok(path)
}

pub(crate) fn resolve_python_with_deadline(
    python: Option<&Path>,
    cwd: &Path,
    deadline: Instant,
) -> Result<PathBuf> {
    let (_, path) = resolve_python_with_version_deadline(python, cwd, deadline)?;
    Ok(path)
}

pub(crate) fn resolve_python_with_version(
    python: Option<&Path>,
    cwd: &Path,
) -> Result<(String, PathBuf)> {
    resolve_python_with_version_deadline(python, cwd, Instant::now() + Duration::from_secs(15))
}

pub(crate) fn resolve_python_with_version_deadline(
    python: Option<&Path>,
    cwd: &Path,
    deadline: Instant,
) -> Result<(String, PathBuf)> {
    if Instant::now() >= deadline {
        bail!("Python interpreter discovery timed out");
    }
    if let Some(python) = python {
        return probe_python_with_deadline(&resolve_relative(python, cwd)?, cwd, deadline);
    }
    for candidate in python_candidates(cwd) {
        if Instant::now() >= deadline {
            bail!("Python interpreter discovery timed out");
        }
        let per_probe = (Instant::now() + Duration::from_secs(5)).min(deadline);
        if let Ok(found) = probe_python_with_deadline(&candidate, cwd, per_probe) {
            return Ok(found);
        }
    }
    if Instant::now() >= deadline {
        bail!("Python interpreter discovery timed out");
    }
    bail!(
        "Python 3.12 or later is required. Select an interpreter or activate a virtual environment."
    )
}

fn is_virtualenv_python(path: &Path) -> bool {
    path.parent()
        .and_then(Path::parent)
        .is_some_and(|env_root| env_root.join("pyvenv.cfg").is_file())
}

fn python_source_label(candidate: &Path, executable: &Path) -> String {
    if is_virtualenv_python(executable) {
        if let Some(name) = executable
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .and_then(|value| value.to_str())
        {
            return name.to_owned();
        }
        return "venv".to_owned();
    }
    for path in [candidate, executable] {
        let s = path.to_string_lossy();
        if s.contains("/.pyenv/") {
            return "pyenv".to_owned();
        }
        if s.contains("/uv/python/") {
            return "uv".to_owned();
        }
        if s.contains("/opt/homebrew/") || s.contains("/usr/local/Cellar/") {
            return "Homebrew".to_owned();
        }
        if s.contains("miniforge")
            || s.contains("mambaforge")
            || s.contains("miniconda")
            || s.contains("anaconda")
            || s.contains("micromamba")
        {
            return "conda".to_owned();
        }
        if s.contains("/Library/Frameworks/Python.framework/") {
            return "Python.org".to_owned();
        }
        if s.contains("/mise/") || s.contains("/.mise/") {
            return "mise".to_owned();
        }
        if s.contains("/.asdf/") {
            return "asdf".to_owned();
        }
    }
    "system".to_owned()
}

fn probe_python(candidate: &Path, cwd: &Path) -> Result<(String, PathBuf)> {
    probe_python_with_deadline(candidate, cwd, Instant::now() + Duration::from_secs(5))
}

fn probe_python_with_deadline(
    candidate: &Path,
    cwd: &Path,
    deadline: Instant,
) -> Result<(String, PathBuf)> {
    if Instant::now() >= deadline {
        bail!("probing Python at {} timed out", candidate.display());
    }
    let mut child = Command::new(candidate)
        .args([
            "-c",
            "import sys; print(f'{sys.version_info.major}.{sys.version_info.minor}.{sys.version_info.micro}\\n{sys.executable}') if sys.version_info >= (3, 12) else sys.exit(1)",
        ])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .with_context(|| format!("launch Python at {}", candidate.display()))?;
    let pgid = libc::pid_t::try_from(child.id()).ok();
    let output = match crate::colab::run_child_with_deadline(&mut child, pgid, None, deadline) {
        Ok(output) => output,
        Err(crate::colab::ChildWaitError::TimedOut) => {
            bail!("probing Python at {} timed out", candidate.display());
        }
        Err(crate::colab::ChildWaitError::Io(err)) => return Err(err),
    };
    ensure!(
        output.status.success(),
        "{} must be Python 3.12 or later",
        candidate.display()
    );
    let stdout = std::str::from_utf8(&output.stdout)?;
    let mut lines = stdout.lines();
    let version = lines.next().unwrap_or("").trim().to_owned();
    let path = PathBuf::from(lines.next().unwrap_or("").trim());
    ensure!(
        !version.is_empty() && path.is_absolute() && path.is_file(),
        "{} did not report a usable interpreter",
        candidate.display()
    );
    Ok((version, path))
}

pub fn discover_pythons(cwd: &Path) -> Vec<DiscoveredPython> {
    const MAX_DISCOVERED: usize = 8;
    const MAX_PROBES: usize = 24;

    let mut discovered = Vec::new();
    let mut seen_keys = HashSet::new();
    for candidate in python_candidates(cwd).into_iter().take(MAX_PROBES) {
        if discovered.len() >= MAX_DISCOVERED {
            break;
        }
        let Ok((version, executable)) = probe_python(&candidate, cwd) else {
            continue;
        };
        let dedup_key = if is_virtualenv_python(&executable) {
            executable.clone()
        } else {
            fs::canonicalize(&executable).unwrap_or_else(|_| executable.clone())
        };
        if !seen_keys.insert(dedup_key) {
            continue;
        }
        let label = python_source_label(&candidate, &executable);
        discovered.push(DiscoveredPython {
            path: executable,
            version,
            label,
        });
    }
    discovered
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
        remote: None,
        host_directory: None,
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
        // The sandbox gives the GUI its own home directory. Keep this path short
        // for sockaddr_un. The helper receives the same directory at spawn.
        #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
        None => std::env::home_dir()
            .context("missing app container")?
            .join(".tb"),
        #[cfg(not(all(target_os = "macos", feature = "mac-app-store")))]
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
        remote: None,
        host_directory: None,
    };
    Ok(client.stream().is_ok().then_some(client))
}

// macOS reserves 104 bytes for the address including the terminating NUL.
// Sandbox container paths include the account name and the bundle identifier.
fn compact_sockets(root: &Path) -> bool {
    cfg!(target_os = "macos") && root.as_os_str().len() + "/".len() + 32 + ".sock".len() >= 104
}

pub(crate) fn session_socket(root: &Path, id: &str) -> PathBuf {
    if compact_sockets(root) {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        use sha2::{Digest as _, Sha256};
        // Retain 80 bits in 14 filename bytes. bind() rejects an occupied name.
        return root.join(URL_SAFE_NO_PAD.encode(&Sha256::digest(id)[..10]));
    }
    root.join(format!("{id}.sock"))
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

pub(crate) fn send(stream: &mut impl Write, value: &impl Serialize) -> Result<()> {
    stream.write_all(&encode(value)?)?;
    Ok(())
}

pub(crate) fn encode(value: &impl Serialize) -> Result<Vec<u8>> {
    encode_with_limit(value, MAX_FRAME as usize)
}

pub(crate) fn encode_with_limit(value: &impl Serialize, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    write_frame(&mut bytes, value, limit)?;
    Ok(bytes)
}

pub(crate) fn encoded_size(value: &impl Serialize, limit: usize) -> Result<usize> {
    write_frame(io::sink(), value, limit)
}

fn write_frame(writer: impl Write, value: &impl Serialize, limit: usize) -> Result<usize> {
    let mut frame = LimitedWriter {
        writer,
        remaining: limit,
    };
    serde_json::to_writer(&mut frame, value)?;
    frame.write_all(b"\n")?;
    Ok(limit - frame.remaining)
}

struct LimitedWriter<W> {
    writer: W,
    remaining: usize,
}

impl<W: Write> Write for LimitedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.remaining {
            return Err(io::Error::other("session message is too large"));
        }
        let count = self.writer.write(bytes)?;
        self.remaining -= count;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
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

    #[test]
    fn store_processes_share_the_bundled_interpreter() {
        let contents = Path::new("/Applications/Turbobook.app/Contents");
        for binary in ["MacOS/Turbobook", "Helpers/turbobook"] {
            assert_eq!(
                bundled_python(&contents.join(binary)),
                Some(contents.join("Helpers/python3.13"))
            );
        }
        assert_eq!(bundled_python(Path::new("/usr/bin/turbobook")), None);
    }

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
    fn find_python_candidate_prefers_explicit_and_local_venv_without_spawning() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let explicit = dir.path().join("custom-py");
        assert_eq!(
            find_python_candidate(Some(&explicit), dir.path()),
            Some(std::path::absolute(&explicit)?)
        );
        assert_eq!(
            find_python_candidate(Some(Path::new("rel/python")), dir.path()),
            Some(std::path::absolute(dir.path().join("rel/python"))?)
        );
        let venv_python = dir.path().join(".venv/bin/python");
        fs::create_dir_all(venv_python.parent().unwrap())?;
        fs::write(&venv_python, b"not even executable")?;
        // Only check .venv preference when VIRTUAL_ENV is not overriding it in the test env.
        if std::env::var_os("VIRTUAL_ENV").is_none() {
            assert_eq!(find_python_candidate(None, dir.path()), Some(venv_python));
        }
        Ok(())
    }

    #[test]
    fn python_candidates_discovers_ancestor_venv_and_gui_locations_ahead_of_system_bin()
    -> Result<()> {
        let fake_home = tempfile::tempdir()?;
        let project = fake_home.path().join("work/project");
        let nested = project.join("notebooks");
        fs::create_dir_all(&nested)?;

        // Ancestor .venv wins for nested notebooks.
        let ancestor_venv = project.join(".venv/bin/python");
        fs::create_dir_all(ancestor_venv.parent().unwrap())?;
        fs::write(&ancestor_venv, b"")?;

        let candidates = python_candidates_with_env(
            &nested,
            None,
            Some(std::ffi::OsStr::new("/usr/bin:/bin:/usr/sbin:/sbin")),
            Some(fake_home.path()),
        );
        assert_eq!(candidates.first(), Some(&ancestor_venv));

        // Without a project venv and with minimal macOS LaunchServices PATH,
        // pyenv/uv/local-bin candidates are discovered ahead of /usr/bin/python3
        // while <3.12 versions and *-config helpers are ignored.
        let outside = tempfile::tempdir()?;
        let pyenv_shim = fake_home.path().join(".pyenv/shims/python3");
        let pyenv_old = fake_home.path().join(".pyenv/versions/3.11.9/bin/python3");
        let pyenv_new = fake_home.path().join(".pyenv/versions/3.13.7/bin/python3");
        let uv_old = fake_home
            .path()
            .join(".local/share/uv/python/cpython-3.11.15-macos-aarch64-none/bin/python3");
        let uv_new = fake_home
            .path()
            .join(".local/share/uv/python/cpython-3.12.12-macos-aarch64-none/bin/python3");
        let local_py314 = fake_home.path().join(".local/bin/python3.14");
        let local_config = fake_home.path().join(".local/bin/python3.14-config");
        for path in [
            &pyenv_shim,
            &pyenv_old,
            &pyenv_new,
            &uv_old,
            &uv_new,
            &local_py314,
            &local_config,
        ] {
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, b"")?;
        }

        let gui_candidates = python_candidates_with_env(
            outside.path(),
            None,
            Some(std::ffi::OsStr::new("/usr/bin:/bin:/usr/sbin:/sbin")),
            Some(fake_home.path()),
        );
        assert_eq!(gui_candidates.first(), Some(&pyenv_shim));
        assert!(gui_candidates.contains(&local_py314));
        assert!(gui_candidates.contains(&pyenv_new));
        assert!(gui_candidates.contains(&uv_new));
        assert!(!gui_candidates.contains(&pyenv_old));
        assert!(!gui_candidates.contains(&uv_old));
        assert!(!gui_candidates.contains(&local_config));
        if let Some(sys_pos) = gui_candidates
            .iter()
            .position(|p| p == Path::new("/usr/bin/python3"))
        {
            let pyenv_pos = gui_candidates
                .iter()
                .position(|p| p == &pyenv_shim)
                .unwrap();
            assert!(pyenv_pos < sys_pos);
        }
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

    #[test]
    fn probe_python_timeout_returns_promptly_when_setsid_descendant_holds_stdout_open() -> Result<()>
    {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let pid_file = dir.path().join("probe_detached.pid");
        let real_py = resolve_python(None, dir.path())?;
        let wrapper = dir.path().join("setsid-python-probe");
        let script = format!(
            "#!/bin/sh\nexec \"{}\" -c \"\nimport subprocess, sys, time\n\
             p = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)'], \
             start_new_session=True, stdin=subprocess.DEVNULL, stdout=sys.stdout, stderr=subprocess.DEVNULL)\n\
             open(r'{}', 'w').write(str(p.pid))\n\
             time.sleep(30)\n\"\n",
            real_py.display(),
            pid_file.display()
        );
        fs::write(&wrapper, script)?;
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;

        let start = Instant::now();
        let err = probe_python_with_deadline(
            &wrapper,
            dir.path(),
            Instant::now() + Duration::from_millis(180),
        )
        .unwrap_err()
        .to_string();
        let elapsed = start.elapsed();

        if let Ok(pid_text) = fs::read_to_string(&pid_file)
            && let Ok(pid) = pid_text.trim().parse::<libc::pid_t>()
            && pid > 0
        {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }

        assert!(err.contains("timed out"), "{err}");
        assert!(
            elapsed < Duration::from_secs(2),
            "detached setsid() descendant blocked probe_python_with_deadline for {elapsed:?}"
        );
        Ok(())
    }
}
