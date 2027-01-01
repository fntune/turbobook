use crate::{
    connections::TableSchema,
    process::{deadline_epoch_ms, timeout_error},
    protocol::{CompletionItem, Outcome, Output, VarInfo},
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashSet,
    io::{BufRead, BufReader, Read, Write},
    net::Shutdown,
    os::{
        fd::AsRawFd,
        unix::{net::UnixStream, process::CommandExt},
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, mpsc::Sender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const SCRIPT: &str = concat!(
    include_str!("../runtime/turbobook_runtime/deadlines.py"),
    "\n",
    include_str!("../runtime/turbobook_runtime/tables.py"),
    "\n",
    include_str!("../runtime/turbobook_runtime/sql_core.py"),
    "\n",
    include_str!("../runtime/turbobook_runtime/worker.py"),
);
const COLAB_BRIDGE_SCRIPT: &str = concat!(
    include_str!("../runtime/turbobook_runtime/deadlines.py"),
    "\n",
    include_str!("../runtime/turbobook_runtime/colab_http.py"),
    "\n",
    include_str!("../runtime/turbobook_runtime/colab_bridge.py"),
);
const SNAPSHOT_CODEC: &str = concat!(
    include_str!("../runtime/turbobook_runtime/exploration_state.py"),
    "\n",
    include_str!("../runtime/turbobook_runtime/checkpoints.py"),
);
const COLAB_FORMATTERS: &str = concat!(
    include_str!("../runtime/turbobook_runtime/tables.py"),
    "\nregister_table_formatter(shell)\n",
    include_str!("../runtime/turbobook_runtime/charts.py"),
);
const COLAB_SQL_CORE: &str = concat!(
    include_str!("../runtime/turbobook_runtime/sql_core.py"),
    "\n",
    include_str!("../runtime/turbobook_runtime/colab_sql.py"),
);
const EXPLORE: &str = concat!(
    include_str!("../runtime/turbobook_runtime/deadlines.py"),
    "\n",
    include_str!("../runtime/turbobook_runtime/exploration.py"),
    "\n",
    include_str!("../runtime/turbobook_runtime/charts.py"),
);
const MAX_FRAME: u64 = 8 * 1024 * 1024;

#[derive(Debug)]
pub(crate) enum WorkerWriteError {
    TimedOutBeforeSend(anyhow::Error),
    PartialWriteCorrupted {
        timed_out: bool,
        source: anyhow::Error,
    },
    FailedBeforeSend(anyhow::Error),
}

impl WorkerWriteError {
    pub(crate) fn is_timed_out(&self) -> bool {
        matches!(
            self,
            Self::TimedOutBeforeSend(_)
                | Self::PartialWriteCorrupted {
                    timed_out: true,
                    ..
                }
        )
    }

    pub(crate) fn is_partial_write(&self) -> bool {
        matches!(self, Self::PartialWriteCorrupted { .. })
    }

    fn source_error(&self) -> &anyhow::Error {
        match self {
            Self::TimedOutBeforeSend(source)
            | Self::PartialWriteCorrupted { source, .. }
            | Self::FailedBeforeSend(source) => source,
        }
    }

    fn from_write_failure(timed_out: bool, written: usize, source: anyhow::Error) -> Self {
        if written > 0 {
            Self::PartialWriteCorrupted { timed_out, source }
        } else if timed_out {
            Self::TimedOutBeforeSend(source)
        } else {
            Self::FailedBeforeSend(source)
        }
    }
}

impl std::fmt::Display for WorkerWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.source_error())
    }
}

impl std::error::Error for WorkerWriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source_error().as_ref())
    }
}

struct RestoreBlockingMode<'a>(&'a UnixStream);

impl Drop for RestoreBlockingMode<'_> {
    fn drop(&mut self) {
        let _ = self.0.set_nonblocking(false);
    }
}

fn deadline_offset_ms(deadline: Instant, ready_at: Instant) -> f64 {
    if deadline >= ready_at {
        deadline.duration_since(ready_at).as_secs_f64() * 1000.0
    } else {
        -(ready_at.duration_since(deadline).as_secs_f64() * 1000.0)
    }
}

fn remaining_inspection_budget(
    default_timeout: Duration,
    deadline: Option<Instant>,
    ready_at: Instant,
) -> std::result::Result<(Duration, u64, f64, Option<Instant>), WorkerWriteError> {
    let now = Instant::now();
    match deadline {
        Some(d) => {
            let effective = d.min(now + default_timeout);
            let remaining = effective.saturating_duration_since(now);
            if remaining.is_zero() {
                return Err(WorkerWriteError::TimedOutBeforeSend(
                    std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "inspection command deadline expired before transmission",
                    )
                    .into(),
                ));
            }
            let timeout_ms = remaining.as_millis().max(1).min(u64::MAX as u128) as u64;
            let offset_ms = deadline_offset_ms(effective, ready_at);
            Ok((remaining, timeout_ms, offset_ms, Some(effective)))
        }
        None => {
            let effective = now + default_timeout;
            let timeout_ms = default_timeout.as_millis().max(1).min(u64::MAX as u128) as u64;
            let offset_ms = deadline_offset_ms(effective, ready_at);
            Ok((default_timeout, timeout_ms, offset_ms, Some(effective)))
        }
    }
}

#[derive(Clone, Debug)]
pub struct WorkerInfo {
    pub pid: u32,
    pub python_version: Option<String>,
    pub rss_bytes: Option<u64>,
    pub extended: bool,
    pub kernel_id: Option<String>,
}

#[derive(Debug)]
pub enum WorkerEvent {
    Output {
        run: String,
        output: Output,
    },
    Finished {
        run: String,
        outcome: Outcome,
        rss_bytes: Option<u64>,
    },
    StdinRequest {
        run: String,
        prompt: String,
        password: bool,
    },
    Variables {
        request_id: String,
        variables: Vec<VarInfo>,
    },
    Completions {
        request_id: String,
        items: Vec<CompletionItem>,
    },
    Schema {
        request_id: String,
        tables: Vec<TableSchema>,
        error: Option<String>,
    },
    Exploration {
        request_id: String,
        result: Value,
        error: Option<String>,
    },
    Checkpoint {
        request_id: String,
        result: Value,
        error: Option<String>,
    },
    Disconnected(String),
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Incoming {
    Ready {
        version: u32,
        #[serde(default)]
        pid: Option<u32>,
        #[serde(default)]
        python_version: Option<String>,
        #[serde(default)]
        rss_bytes: Option<u64>,
        #[serde(default)]
        kernel_id: Option<String>,
    },
    StartupError {
        message: String,
    },
    Output {
        run: String,
        output: Output,
    },
    Finished {
        run: String,
        outcome: Outcome,
        #[serde(default)]
        rss_bytes: Option<u64>,
    },
    StdinRequest {
        run: String,
        #[serde(default)]
        prompt: String,
        #[serde(default)]
        password: bool,
    },
    Variables {
        request_id: String,
        #[serde(default)]
        variables: Vec<VarInfo>,
    },
    Completions {
        request_id: String,
        #[serde(default)]
        items: Vec<CompletionItem>,
    },
    Schema {
        request_id: String,
        #[serde(default)]
        tables: Vec<TableSchema>,
        #[serde(default)]
        error: Option<String>,
    },
    Exploration {
        request_id: String,
        result: Value,
        #[serde(default)]
        error: Option<String>,
    },
    Checkpoint {
        request_id: String,
        result: Value,
        error: Option<String>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Serialize)]
#[serde(tag = "command", rename_all = "snake_case")]
enum Outgoing<'a> {
    Execute {
        run: &'a str,
        source: &'a str,
    },
    ExecuteSql {
        run: &'a str,
        sql: &'a str,
        connection: Option<&'a Value>,
        into: Option<&'a str>,
    },
    Interrupt {
        run: &'a str,
    },
    InspectVars {
        request_id: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        deadline_offset_ms: Option<f64>,
    },
    Complete {
        request_id: &'a str,
        code: &'a str,
        line: usize,
        col: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        deadline_offset_ms: Option<f64>,
    },
    IntrospectSchema {
        request_id: &'a str,
        connection: Option<&'a Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        deadline_offset_ms: Option<f64>,
    },
    StdinReply {
        run: &'a str,
        text: Option<&'a str>,
    },
    WidgetUpdate {
        widget_id: &'a str,
        value: &'a Value,
    },
    ExplorationRequest {
        request_id: &'a str,
        action: &'a Value,
    },
    ExecuteExperiment {
        run: &'a str,
        exploration: &'a str,
        source: &'a str,
        names: &'a [String],
    },
}

#[derive(Serialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub(crate) enum CheckpointCommand<'a> {
    #[serde(rename = "checkpoint_capture")]
    Capture {
        names: &'a [String],
        budget_bytes: u64,
    },
    #[serde(rename = "checkpoint_restore")]
    Restore { manifest_sha256: &'a str },
    #[serde(rename = "checkpoint_delete")]
    Delete { manifest_sha256: &'a str },
    #[serde(rename = "checkpoint_download")]
    Download { manifest_sha256: &'a str },
}

#[derive(Serialize)]
struct CheckpointRequest<'a> {
    request_id: &'a str,
    checkpoint_id: &'a str,
    root: &'a Path,
    #[serde(flatten)]
    command: CheckpointCommand<'a>,
}

pub struct Worker {
    checkpoints: std::sync::mpsc::Receiver<(String, Value, Option<String>)>,
    sync_checkpoints: Arc<Mutex<HashSet<String>>>,
    child: Child,
    socket: UnixStream,
    reader: Option<JoinHandle<()>>,
    last_run: Option<String>,
    info: WorkerInfo,
    ready_at: Instant,
    shutdown_timeout: Duration,
}

struct SyncCheckpointGuard {
    ids: Arc<Mutex<HashSet<String>>>,
    id: String,
}

impl Drop for SyncCheckpointGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.ids.lock() {
            guard.remove(&self.id);
        }
    }
}

struct WorkerLaunch<'a> {
    script: &'a str,
    python_flags: &'a [&'a str],
    arguments: &'a [&'a str],
    initial_frame: Option<&'a Value>,
    deadline: Instant,
}

pub(crate) const COLAB_STARTUP_TIMEOUT: Duration = Duration::from_secs(65);
const LOCAL_STARTUP_TIMEOUT: Duration = Duration::from_secs(8);
const SANDBOX_STARTUP_TIMEOUT: Duration = Duration::from_secs(18);

impl Worker {
    pub(crate) fn launch(
        python: &Path,
        cwd: &Path,
        backend: &crate::colab::KernelBackend,
        restart: bool,
        branch: bool,
        tx: Sender<WorkerEvent>,
    ) -> Result<Self> {
        let default_limit = match backend {
            crate::colab::KernelBackend::Local => LOCAL_STARTUP_TIMEOUT,
            crate::colab::KernelBackend::Sandbox => SANDBOX_STARTUP_TIMEOUT,
            crate::colab::KernelBackend::Colab { .. } => COLAB_STARTUP_TIMEOUT,
        };
        Self::launch_with_deadline(
            python,
            cwd,
            backend,
            restart,
            branch,
            Instant::now() + default_limit,
            tx,
        )
    }

    pub(crate) fn launch_with_deadline(
        python: &Path,
        cwd: &Path,
        backend: &crate::colab::KernelBackend,
        restart: bool,
        branch: bool,
        deadline: Instant,
        tx: Sender<WorkerEvent>,
    ) -> Result<Self> {
        match backend {
            crate::colab::KernelBackend::Sandbox => {
                Worker::start_sandbox_with_deadline(python, cwd, deadline, tx)
            }
            crate::colab::KernelBackend::Local => {
                Worker::start_with_deadline(python, cwd, deadline, tx)
            }
            crate::colab::KernelBackend::Colab {
                runtime_name,
                kernel_id,
                ..
            } => {
                let runtime_name = crate::colab::validate_runtime_name(runtime_name)?;
                let connect = serde_json::json!({
                    "command": "connect",
                    "runtime_name": runtime_name,
                    "kernel_id": kernel_id,
                    "restart": restart,
                    "branch": branch,
                });
                Worker::start_colab_with_deadline(python, cwd, &connect, deadline, tx)
            }
        }
    }

    pub(crate) fn execute(&mut self, run: &str, source: &str) -> Result<()> {
        self.send(&Outgoing::Execute { run, source })?;
        self.last_run = Some(run.to_owned());
        Ok(())
    }

    pub(crate) fn execute_sql(
        &mut self,
        run: &str,
        sql: &str,
        connection: Option<&Value>,
        into: Option<&str>,
    ) -> Result<()> {
        self.send(&Outgoing::ExecuteSql {
            run,
            sql,
            connection,
            into,
        })?;
        self.last_run = Some(run.to_owned());
        Ok(())
    }

    pub(crate) fn interrupt(&self) -> Result<()> {
        let run = self
            .last_run
            .as_deref()
            .context("no run has been sent to Python")?;
        self.send(&Outgoing::Interrupt { run })
    }

    fn send_inspection_with_deadline<'a>(
        &self,
        default_timeout: Duration,
        deadline: Option<Instant>,
        build: impl FnOnce(u64, f64) -> Outgoing<'a>,
    ) -> std::result::Result<Duration, WorkerWriteError> {
        let (remaining, timeout_ms, offset_ms, write_deadline) =
            remaining_inspection_budget(default_timeout, deadline, self.ready_at)?;
        let msg = build(timeout_ms, offset_ms);
        self.write_json_with_deadline(&msg, write_deadline)?;
        Ok(write_deadline
            .map(|d| d.saturating_duration_since(Instant::now()))
            .unwrap_or(remaining))
    }

    pub(crate) fn inspect_vars_with_deadline(
        &self,
        request_id: &str,
        default_timeout: Duration,
        deadline: Option<Instant>,
    ) -> std::result::Result<Duration, WorkerWriteError> {
        self.send_inspection_with_deadline(default_timeout, deadline, |timeout_ms, offset_ms| {
            Outgoing::InspectVars {
                request_id,
                timeout_ms: Some(timeout_ms),
                deadline_offset_ms: Some(offset_ms),
            }
        })
    }

    pub(crate) fn checkpoint(
        &self,
        root: &Path,
        checkpoint_id: &str,
        command: CheckpointCommand<'_>,
    ) -> Result<Value> {
        self.checkpoint_with_deadline(
            root,
            checkpoint_id,
            command,
            Instant::now() + Duration::from_secs(300),
        )
    }

    pub(crate) fn checkpoint_with_deadline(
        &self,
        root: &Path,
        checkpoint_id: &str,
        command: CheckpointCommand<'_>,
        deadline: Instant,
    ) -> Result<Value> {
        let effective_deadline = deadline.min(Instant::now() + Duration::from_secs(300));
        anyhow::ensure!(
            Instant::now() < effective_deadline,
            "checkpoint interrupted or worker unavailable"
        );
        let id = uuid::Uuid::new_v4().simple().to_string();
        {
            let mut guard = self
                .sync_checkpoints
                .lock()
                .map_err(|_| anyhow::anyhow!("checkpoint routing lock poisoned"))?;
            guard.insert(id.clone());
        }
        let _guard = SyncCheckpointGuard {
            ids: self.sync_checkpoints.clone(),
            id: id.clone(),
        };
        self.send(&CheckpointRequest {
            request_id: &id,
            checkpoint_id,
            root,
            command,
        })?;
        loop {
            let (request_id, result, error) = self
                .checkpoints
                .recv_timeout(effective_deadline.saturating_duration_since(Instant::now()))
                .context("checkpoint interrupted or worker unavailable")?;
            if request_id != id {
                continue;
            }
            if let Some(error) = error {
                bail!("{error}");
            }
            anyhow::ensure!(
                result["checkpoint_id"] == checkpoint_id,
                "checkpoint reply ID mismatch"
            );
            return Ok(result);
        }
    }

    pub fn start(python: &Path, cwd: &Path, sink: Sender<WorkerEvent>) -> Result<Self> {
        Self::start_with_deadline(python, cwd, Instant::now() + LOCAL_STARTUP_TIMEOUT, sink)
    }

    pub(crate) fn start_with_deadline(
        python: &Path,
        cwd: &Path,
        deadline: Instant,
        sink: Sender<WorkerEvent>,
    ) -> Result<Self> {
        let effective_deadline = deadline.min(Instant::now() + LOCAL_STARTUP_TIMEOUT);
        if Instant::now() >= effective_deadline {
            return Err(timeout_error("Python worker startup timed out"));
        }
        Self::start_internal(
            python,
            cwd,
            WorkerLaunch {
                script: SCRIPT,
                python_flags: &[],
                arguments: &[SNAPSHOT_CODEC, EXPLORE],
                initial_frame: None,
                deadline: effective_deadline,
            },
            sink,
        )
    }

    /// Run Python in a disposable Docker container with no host mounts or network.
    pub(crate) fn start_sandbox_with_deadline(
        python: &Path,
        cwd: &Path,
        deadline: Instant,
        sink: Sender<WorkerEvent>,
    ) -> Result<Self> {
        let effective_deadline = deadline.min(Instant::now() + SANDBOX_STARTUP_TIMEOUT);
        if Instant::now() >= effective_deadline {
            return Err(timeout_error("sandbox startup timed out"));
        }
        Self::start_internal(
            python,
            cwd,
            WorkerLaunch {
                script: SCRIPT,
                python_flags: &[],
                arguments: &[SNAPSHOT_CODEC, EXPLORE, "--container"],
                initial_frame: None,
                deadline: effective_deadline,
            },
            sink,
        )
    }

    /// Start the remote Google Colab bridge worker, sending the connect command over the private
    /// `socketpair` (never CLI argv) and waiting up to 65s for the remote Jupyter kernel handshake.
    pub(crate) fn start_colab_with_deadline(
        python: &Path,
        cwd: &Path,
        connect: &Value,
        deadline: Instant,
        sink: Sender<WorkerEvent>,
    ) -> Result<Self> {
        Self::start_colab_with_deadline_and_lookup(
            python,
            cwd,
            connect,
            deadline,
            crate::colab::installed_cli_python,
            sink,
        )
    }

    fn start_colab_with_deadline_and_lookup(
        python: &Path,
        cwd: &Path,
        connect: &Value,
        deadline: Instant,
        lookup: impl FnOnce() -> Option<std::path::PathBuf>,
        sink: Sender<WorkerEvent>,
    ) -> Result<Self> {
        // Clamp to `min(caller_deadline, now + COLAB_STARTUP_TIMEOUT)` BEFORE interpreter lookup
        // and preserve that single absolute `Instant` (never reconstructing `now + duration`).
        let effective_deadline = deadline.min(Instant::now() + COLAB_STARTUP_TIMEOUT);
        if Instant::now() >= effective_deadline {
            return Err(timeout_error("Colab worker startup timed out"));
        }
        let installed = lookup();
        if Instant::now() >= effective_deadline {
            return Err(timeout_error("Colab worker startup timed out"));
        }
        Self::start_internal(
            installed.as_deref().unwrap_or(python),
            cwd,
            WorkerLaunch {
                script: COLAB_BRIDGE_SCRIPT,
                python_flags: &["-I"],
                arguments: &[SNAPSHOT_CODEC, COLAB_FORMATTERS, COLAB_SQL_CORE],
                initial_frame: Some(connect),
                deadline: effective_deadline,
            },
            sink,
        )
    }

    #[cfg(test)]
    pub(crate) fn start_with_script(
        python: &Path,
        cwd: &Path,
        script: &str,
        sink: Sender<WorkerEvent>,
    ) -> Result<Self> {
        Self::start_with_script_deadline(
            python,
            cwd,
            script,
            Instant::now() + Duration::from_secs(8),
            sink,
        )
    }

    #[cfg(test)]
    pub(crate) fn start_with_script_deadline(
        python: &Path,
        cwd: &Path,
        script: &str,
        deadline: Instant,
        sink: Sender<WorkerEvent>,
    ) -> Result<Self> {
        Self::start_internal(
            python,
            cwd,
            WorkerLaunch {
                script,
                python_flags: &[],
                arguments: &[],
                initial_frame: None,
                deadline,
            },
            sink,
        )
    }

    #[cfg(test)]
    pub(crate) fn set_shutdown_timeout_for_test(&mut self, timeout: Duration) {
        self.shutdown_timeout = timeout;
    }

    #[cfg(test)]
    pub(crate) fn set_send_buf_size_for_test(&self, size: libc::c_int) -> std::io::Result<()> {
        // SAFETY: `self.socket` is an open socket fd and `&size` is a valid `c_int` buffer.
        let rc = unsafe {
            libc::setsockopt(
                self.socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&size as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    fn start_internal(
        python: &Path,
        cwd: &Path,
        launch: WorkerLaunch<'_>,
        sink: Sender<WorkerEvent>,
    ) -> Result<Self> {
        if Instant::now() >= launch.deadline {
            return Err(timeout_error("Python worker startup timed out"));
        }
        let (socket, child_socket) = UnixStream::pair().context("create Python worker socket")?;
        let fd = child_socket.as_raw_fd();
        let deadline_ms = deadline_epoch_ms(launch.deadline);
        let mut command = Command::new(python);
        command
            .current_dir(cwd)
            .env("TB_DEADLINE_EPOCH_MS", deadline_ms.to_string())
            .args(launch.python_flags)
            .args(["-u", "-c", launch.script, &fd.to_string()])
            .args(launch.arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        // Only the child side of the private connection survives exec.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command
            .spawn()
            .with_context(|| format!("launch Python at {}", python.display()))?;
        drop(child_socket);
        let child_pid = child.id();
        let (checkpoint_tx, checkpoints) = std::sync::mpsc::channel();
        let sync_checkpoints = Arc::new(Mutex::new(HashSet::new()));
        let reader_sync_checkpoints = sync_checkpoints.clone();
        // Keep `shutdown_timeout` at ZERO while startup is still pending so a startup timeout
        // never blocks an extra 40s in `Drop` past the caller's deadline; promote to the
        // graceful shutdown timeout only once `Incoming::Ready` succeeds.
        let ready_shutdown_timeout = if launch.initial_frame.is_some() {
            // The Colab worker may need the delayed kernel ID to release it.
            Duration::from_secs(40)
        } else if !launch.arguments.is_empty() {
            Duration::from_secs(4)
        } else {
            Duration::ZERO
        };
        let mut worker = Self {
            checkpoints,
            sync_checkpoints,
            child,
            socket,
            reader: None,
            last_run: None,
            ready_at: Instant::now(),
            shutdown_timeout: Duration::ZERO,
            info: WorkerInfo {
                pid: child_pid,
                python_version: None,
                rss_bytes: None,
                extended: false,
                kernel_id: None,
            },
        };

        if let Some(frame_value) = launch.initial_frame {
            let mut frame = serde_json::to_vec(frame_value)?;
            frame.push(b'\n');
            write_all_with_deadline(&worker.socket, &frame, launch.deadline)
                .context("send initial connect command to Colab worker")?;
        }

        let mut reader = BufReader::new(worker.socket.try_clone()?);
        match read_message_with_deadline(&mut reader, launch.deadline)
            .with_context(|| format!("wait for Python at {} to start", python.display()))?
        {
            Incoming::Ready {
                version: version @ (1 | 2),
                pid,
                python_version,
                rss_bytes,
                kernel_id,
            } => {
                worker.ready_at = Instant::now();
                worker.info = WorkerInfo {
                    pid: pid.unwrap_or(child_pid),
                    extended: version >= 2
                        || pid.is_some()
                        || python_version.is_some()
                        || rss_bytes.is_some(),
                    python_version,
                    rss_bytes,
                    kernel_id,
                };
            }
            Incoming::Ready { version, .. } => {
                bail!("unsupported Python worker version {version}")
            }
            Incoming::StartupError { message } => bail!("{message}"),
            _ => bail!("Python worker did not send a startup message"),
        }
        worker.shutdown_timeout = ready_shutdown_timeout;
        worker.socket.set_read_timeout(None)?;
        worker
            .socket
            .set_write_timeout(Some(Duration::from_secs(5)))?;
        let mut event_reader = EventReader::from_startup_reader(reader);
        worker.reader = Some(
            thread::Builder::new()
                .name("turbobook-python-events".into())
                .spawn(move || {
                    loop {
                        let event = match event_reader.read_message() {
                            Ok(Incoming::Output { run, output }) => {
                                WorkerEvent::Output { run, output }
                            }
                            Ok(Incoming::Finished {
                                run,
                                outcome,
                                rss_bytes,
                            }) => WorkerEvent::Finished {
                                run,
                                outcome,
                                rss_bytes,
                            },
                            Ok(Incoming::StdinRequest {
                                run,
                                prompt,
                                password,
                            }) => WorkerEvent::StdinRequest {
                                run,
                                prompt,
                                password,
                            },
                            Ok(Incoming::Variables {
                                request_id,
                                variables,
                            }) => WorkerEvent::Variables {
                                request_id,
                                variables,
                            },
                            Ok(Incoming::Completions { request_id, items }) => {
                                WorkerEvent::Completions { request_id, items }
                            }
                            Ok(Incoming::Schema {
                                request_id,
                                tables,
                                error,
                            }) => WorkerEvent::Schema {
                                request_id,
                                tables,
                                error,
                            },
                            Ok(Incoming::Exploration {
                                request_id,
                                result,
                                error,
                            }) => WorkerEvent::Exploration {
                                request_id,
                                result,
                                error,
                            },
                            Ok(Incoming::Checkpoint {
                                request_id,
                                result,
                                error,
                            }) => {
                                let is_sync = reader_sync_checkpoints
                                    .lock()
                                    .map(|mut guard| guard.remove(&request_id))
                                    .unwrap_or(false);
                                if is_sync {
                                    if checkpoint_tx.send((request_id, result, error)).is_err() {
                                        break;
                                    }
                                    continue;
                                }
                                WorkerEvent::Checkpoint {
                                    request_id,
                                    result,
                                    error,
                                }
                            }
                            Ok(Incoming::Unknown) => continue,
                            Ok(Incoming::StartupError { message }) => {
                                WorkerEvent::Disconnected(message)
                            }
                            Ok(Incoming::Ready { .. }) => WorkerEvent::Disconnected(
                                "unexpected Python startup message".into(),
                            ),
                            Err(error) => WorkerEvent::Disconnected(format!("{error:#}")),
                        };
                        let disconnected = matches!(event, WorkerEvent::Disconnected(_));
                        if sink.send(event).is_err() || disconnected {
                            break;
                        }
                    }
                })?,
        );
        Ok(worker)
    }

    pub fn info(&self) -> &WorkerInfo {
        &self.info
    }

    pub(crate) fn shutdown_socket(&self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }

    pub fn exploration_request(&self, request_id: &str, action: &Value) -> Result<()> {
        self.send(&Outgoing::ExplorationRequest { request_id, action })
    }

    pub(crate) fn start_checkpoint(
        &self,
        request_id: &str,
        root: &Path,
        checkpoint_id: &str,
        command: CheckpointCommand<'_>,
    ) -> Result<()> {
        self.send(&CheckpointRequest {
            request_id,
            checkpoint_id,
            root,
            command,
        })
    }

    pub fn execute_experiment(&mut self, run: &str, exploration: &str, source: &str) -> Result<()> {
        self.send_experiment(run, exploration, source, &[])
    }

    pub fn execute_one_shot(&mut self, run: &str, source: &str, names: &[String]) -> Result<()> {
        self.send_experiment(run, "", source, names)
    }

    fn send_experiment(
        &mut self,
        run: &str,
        exploration: &str,
        source: &str,
        names: &[String],
    ) -> Result<()> {
        self.send(&Outgoing::ExecuteExperiment {
            run,
            exploration,
            source,
            names,
        })?;
        self.last_run = Some(run.to_owned());
        Ok(())
    }

    pub(crate) fn complete_with_deadline(
        &self,
        request_id: &str,
        code: &str,
        line: usize,
        col: usize,
        default_timeout: Duration,
        deadline: Option<Instant>,
    ) -> std::result::Result<Duration, WorkerWriteError> {
        self.send_inspection_with_deadline(default_timeout, deadline, |timeout_ms, offset_ms| {
            Outgoing::Complete {
                request_id,
                code,
                line,
                col,
                timeout_ms: Some(timeout_ms),
                deadline_offset_ms: Some(offset_ms),
            }
        })
    }

    pub(crate) fn introspect_schema_with_deadline(
        &self,
        request_id: &str,
        connection: Option<&Value>,
        default_timeout: Duration,
        deadline: Option<Instant>,
    ) -> std::result::Result<Duration, WorkerWriteError> {
        self.send_inspection_with_deadline(default_timeout, deadline, |timeout_ms, offset_ms| {
            Outgoing::IntrospectSchema {
                request_id,
                connection,
                timeout_ms: Some(timeout_ms),
                deadline_offset_ms: Some(offset_ms),
            }
        })
    }

    pub fn stdin_reply(&self, run: &str, text: &str) -> Result<()> {
        self.send(&Outgoing::StdinReply {
            run,
            text: Some(text),
        })
    }

    pub fn stdin_eof(&self, run: &str) -> Result<()> {
        self.send(&Outgoing::StdinReply { run, text: None })
    }

    pub fn widget_update(&self, widget_id: &str, value: &Value) -> Result<()> {
        self.send(&Outgoing::WidgetUpdate { widget_id, value })
    }

    fn write_json_with_deadline(
        &self,
        request: &impl Serialize,
        deadline: Option<Instant>,
    ) -> std::result::Result<(), WorkerWriteError> {
        if let Some(d) = deadline
            && Instant::now() >= d
        {
            return Err(WorkerWriteError::TimedOutBeforeSend(
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "Python command write timed out before sending",
                )
                .into(),
            ));
        }
        let mut frame = serde_json::to_vec(request)
            .map_err(|err| WorkerWriteError::FailedBeforeSend(err.into()))?;
        frame.push(b'\n');
        if frame.len() as u64 > MAX_FRAME {
            return Err(WorkerWriteError::FailedBeforeSend(anyhow::anyhow!(
                "Python request exceeds the 8 MiB frame limit"
            )));
        }
        let Some(deadline) = deadline else {
            return (&self.socket)
                .write_all(&frame)
                .context("send command to Python")
                .map_err(WorkerWriteError::FailedBeforeSend);
        };
        if deadline.saturating_duration_since(Instant::now()).is_zero() {
            return Err(WorkerWriteError::TimedOutBeforeSend(
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "Python command write timed out before sending",
                )
                .into(),
            ));
        }
        if let Err(err) = self.socket.set_nonblocking(true) {
            return Err(WorkerWriteError::FailedBeforeSend(err.into()));
        }
        let _restore = RestoreBlockingMode(&self.socket);
        let mut written = 0usize;
        while written < frame.len() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(WorkerWriteError::from_write_failure(
                    true,
                    written,
                    std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "Python command write timed out",
                    )
                    .into(),
                ));
            }
            match (&self.socket).write(&frame[written..]) {
                Ok(0) => {
                    return Err(WorkerWriteError::from_write_failure(
                        false,
                        written,
                        anyhow::anyhow!("Python worker disconnected during command write"),
                    ));
                }
                Ok(n) => written += n,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(WorkerWriteError::from_write_failure(
                            true,
                            written,
                            std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "Python command write timed out",
                            )
                            .into(),
                        ));
                    }
                    let poll_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
                    let mut pfd = libc::pollfd {
                        fd: self.socket.as_raw_fd(),
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    // SAFETY: `pfd` references a valid open socket file descriptor.
                    let rc = unsafe { libc::poll(&mut pfd, 1, poll_ms) };
                    if Instant::now() >= deadline {
                        return Err(WorkerWriteError::from_write_failure(
                            true,
                            written,
                            std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "Python command write timed out",
                            )
                            .into(),
                        ));
                    }
                    if rc < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        return Err(WorkerWriteError::from_write_failure(
                            false,
                            written,
                            anyhow::Error::from(err)
                                .context("poll Python worker socket for write readiness"),
                        ));
                    }
                    if rc == 0 {
                        return Err(WorkerWriteError::from_write_failure(
                            true,
                            written,
                            std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "Python command write timed out",
                            )
                            .into(),
                        ));
                    }
                    if pfd.revents & libc::POLLNVAL != 0 {
                        return Err(WorkerWriteError::from_write_failure(
                            false,
                            written,
                            anyhow::anyhow!(
                                "Python worker socket became invalid during command write"
                            ),
                        ));
                    }
                }
                Err(error) => {
                    return Err(WorkerWriteError::from_write_failure(
                        false,
                        written,
                        anyhow::Error::from(error).context("send command to Python"),
                    ));
                }
            }
        }
        Ok(())
    }

    fn send(&self, request: &impl Serialize) -> Result<()> {
        let mut frame = serde_json::to_vec(request)?;
        frame.push(b'\n');
        if frame.len() as u64 > MAX_FRAME {
            bail!("Python request exceeds the 8 MiB frame limit");
        }
        (&self.socket)
            .write_all(&frame)
            .context("send command to Python")
    }
}

fn write_all_with_deadline(socket: &UnixStream, mut buf: &[u8], deadline: Instant) -> Result<()> {
    while !buf.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timeout_error("Python worker startup write timed out"));
        }
        socket.set_write_timeout(Some(remaining.min(Duration::from_secs(5))))?;
        match (&*socket).write(buf) {
            Ok(0) => bail!("Python worker disconnected during startup write"),
            Ok(n) => buf = &buf[n..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err(timeout_error("Python worker startup write timed out"));
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn read_message_with_deadline(
    reader: &mut BufReader<UnixStream>,
    deadline: Instant,
) -> Result<Incoming> {
    let mut frame = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timeout_error("Python worker startup timed out"));
        }
        reader.get_ref().set_read_timeout(Some(remaining))?;
        let chunk = match reader.fill_buf() {
            Ok(chunk) => chunk,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err(timeout_error("Python worker startup timed out"));
            }
            Err(error) => return Err(error.into()),
        };
        if chunk.is_empty() {
            bail!("Python worker disconnected");
        }
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if (frame.len() + take) as u64 > MAX_FRAME {
                bail!("invalid Python event frame");
            }
            frame.extend_from_slice(&chunk[..take]);
            reader.consume(take);
            break;
        }
        if (frame.len() + chunk.len()) as u64 > MAX_FRAME {
            bail!("invalid Python event frame");
        }
        frame.extend_from_slice(chunk);
        let len = chunk.len();
        reader.consume(len);
    }
    serde_json::from_slice(&frame).context("decode Python event")
}

struct EventReader {
    stream: UnixStream,
    buf: Vec<u8>,
}

impl EventReader {
    fn from_startup_reader(reader: BufReader<UnixStream>) -> Self {
        let buf = reader.buffer().to_vec();
        let stream = reader.into_inner();
        Self { stream, buf }
    }

    fn read_message(&mut self) -> Result<Incoming> {
        let mut chunk = [0u8; 8192];
        loop {
            if let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                let line_len = pos + 1;
                if line_len as u64 > MAX_FRAME {
                    bail!("invalid Python event frame");
                }
                let parsed =
                    serde_json::from_slice(&self.buf[..line_len]).context("decode Python event");
                self.buf.drain(..line_len);
                return parsed;
            }
            if self.buf.len() as u64 >= MAX_FRAME {
                bail!("invalid Python event frame");
            }
            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    if self.buf.is_empty() {
                        bail!("Python worker disconnected");
                    }
                    bail!("invalid Python event frame");
                }
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    // The writer shares this Unix socket's open file description and temporarily
                    // enables `O_NONBLOCK` during bounded inspection writes. Preserve any partial
                    // frame bytes in `self.buf` and wait for readability/EOF via `poll(POLLIN)`.
                    let mut pfd = libc::pollfd {
                        fd: self.stream.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: `pfd` references the valid open socket owned by `self.stream`.
                    let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
                    if rc < 0 {
                        let poll_err = std::io::Error::last_os_error();
                        if poll_err.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        return Err(anyhow::Error::from(poll_err)
                            .context("poll Python worker socket for events"));
                    }
                    if pfd.revents & libc::POLLNVAL != 0 {
                        bail!("Python worker socket became invalid");
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
        let mut exited = false;
        if !self.shutdown_timeout.is_zero() {
            let deadline = Instant::now() + self.shutdown_timeout;
            while Instant::now() < deadline {
                if matches!(self.child.try_wait(), Ok(Some(_))) {
                    exited = true;
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        if !exited {
            // The child leads its own group and stays unreaped until after this signal.
            if let Ok(pgid) = libc::pid_t::try_from(self.child.id())
                && pgid > 0
            {
                unsafe { libc::kill(-pgid, libc::SIGKILL) };
            }
            let _ = self.child.wait();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::mpsc;

    #[test]
    fn embedded_worker_script_fits_within_linux_argv_limit() {
        // Linux enforces MAX_ARG_STRLEN (128 KiB) on each argv element passed to `python -c`.
        for (name, script) in [
            ("SCRIPT", SCRIPT),
            ("COLAB_API_SCRIPT", crate::colab::COLAB_API_SCRIPT),
            ("COLAB_BRIDGE_SCRIPT", COLAB_BRIDGE_SCRIPT),
            ("SNAPSHOT_CODEC", SNAPSHOT_CODEC),
            ("COLAB_FORMATTERS", COLAB_FORMATTERS),
            ("COLAB_SQL_CORE", COLAB_SQL_CORE),
            ("EXPLORE", EXPLORE),
        ] {
            assert!(
                script.len() < 120 * 1024,
                "embedded {name} is {} bytes; must stay below 120 KiB safety budget",
                script.len()
            );
        }
    }

    #[test]
    fn embedded_worker_runs_outside_checkout_and_preserves_globals() -> Result<()> {
        let cwd = tempfile::tempdir()?;
        let python = crate::python::resolve_python(None, cwd.path())?;
        let (sender, receiver) = mpsc::channel();
        let mut worker = Worker::start(&python, cwd.path(), sender)?;
        assert!(worker.info().pid > 0);
        worker.execute("setup", "x = 41")?;
        assert!(matches!(
            receiver.recv_timeout(Duration::from_secs(5))?,
            WorkerEvent::Finished { run, outcome: Outcome::Succeeded, .. } if run == "setup"
        ));
        worker.execute("result", "x + 1")?;
        assert!(matches!(
            receiver.recv_timeout(Duration::from_secs(5))?,
            WorkerEvent::Output { run, output } if run == "result" && output.text.as_deref() == Some("42")
        ));
        assert!(matches!(
            receiver.recv_timeout(Duration::from_secs(5))?,
            WorkerEvent::Finished { run, outcome: Outcome::Succeeded, .. } if run == "result"
        ));
        Ok(())
    }

    #[test]
    fn embedded_colab_bridge_script_starts_outside_checkout() -> Result<()> {
        let cwd = tempfile::tempdir()?;
        let python = crate::python::resolve_python(None, cwd.path())?;
        let (mut parent, child_sock) = UnixStream::pair()?;
        let child_fd = child_sock.as_raw_fd();
        parent.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut command = Command::new(&python);
        command
            .args([
                "-I",
                "-u",
                "-c",
                COLAB_BRIDGE_SCRIPT,
                &child_fd.to_string(),
                SNAPSHOT_CODEC,
                COLAB_FORMATTERS,
                COLAB_SQL_CORE,
            ])
            .current_dir(cwd.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(child_fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn()?;
        drop(child_sock);
        parent.write_all(b"{\"command\":\"unexpected\"}\n")?;
        parent.flush()?;
        let mut line = String::new();
        BufReader::new(&parent).read_line(&mut line)?;
        let frame: Value = serde_json::from_str(&line)?;
        assert_eq!(
            frame.get("event").and_then(Value::as_str),
            Some("startup_error")
        );
        let _ = child.wait()?;
        Ok(())
    }

    #[test]
    fn extended_worker_forwards_vars_complete_stdin_widget_sql_and_telemetry() -> Result<()> {
        let mock_script = r#"
import json, os, socket, sys

def send(sock, obj):
    sock.sendall((json.dumps(obj) + "\n").encode("utf-8"))

with socket.socket(fileno=int(sys.argv[1])) as sock:
    send(sock, {"event": "ready", "version": 1, "pid": os.getpid(), "python_version": "3.12.9", "rss_bytes": 4096})
    with sock.makefile("rb") as ch:
        while line := ch.readline():
            msg = json.loads(line)
            cmd = msg["command"]
            if cmd == "inspect_vars":
                send(sock, {
                    "event": "variables",
                    "request_id": msg["request_id"],
                    "variables": [{
                        "name": "df",
                        "type_name": "DataFrame",
                        "module": "pandas.core.frame",
                        "shape": [10, 2],
                        "size_bytes": 512,
                        "preview": "10x2 DataFrame",
                        "columns": [["id", "int64"], ["name", "object"]],
                    }],
                })
            elif cmd == "complete":
                send(sock, {
                    "event": "completions",
                    "request_id": msg["request_id"],
                    "items": [{
                        "label": "describe",
                        "kind": "method",
                        "detail": "() -> DataFrame",
                        "insert_text": "describe",
                        "source": "runtime",
                    }],
                })
            elif cmd == "execute":
                send(sock, {"event": "future_unknown_event", "request_id": "ignored"})
                send(sock, {"event": "stdin_request", "run": msg["run"], "prompt": "Name: ", "password": False})
            elif cmd == "stdin_reply":
                send(sock, {"event": "output", "run": msg["run"], "output": {"type": "stdout", "name": "stdout", "text": msg["text"]}})
                send(sock, {"event": "finished", "run": msg["run"], "outcome": "succeeded", "rss_bytes": 8192})
            elif cmd == "widget_update":
                send(sock, {"event": "output", "run": "w", "output": {"type": "stdout", "text": f"{msg['widget_id']}={msg['value']}"}})
            elif cmd == "execute_sql":
                send(sock, {"event": "output", "run": msg["run"], "output": {"type": "execute_result", "text": f"sql:{msg['sql']}:into={msg['into']}"}})
                send(sock, {"event": "finished", "run": msg["run"], "outcome": "succeeded", "rss_bytes": 16384})
            elif cmd == "introspect_schema":
                send(sock, {
                    "event": "schema",
                    "request_id": msg["request_id"],
                    "tables": [{
                        "name": "users",
                        "columns": [{"name": "id", "dtype": "INTEGER"}],
                    }],
                })
"#;
        let cwd = tempfile::tempdir()?;
        let python = crate::python::resolve_python(None, cwd.path())?;
        let (sender, receiver) = mpsc::channel();
        let mut worker = Worker::start_with_script(&python, cwd.path(), mock_script, sender)?;
        assert!(worker.info().extended);
        assert_eq!(worker.info().python_version.as_deref(), Some("3.12.9"));
        assert_eq!(worker.info().rss_bytes, Some(4096));

        worker.inspect_vars_with_deadline("v1", Duration::from_secs(8), None)?;
        match receiver.recv_timeout(Duration::from_secs(5))? {
            WorkerEvent::Variables {
                request_id,
                variables,
            } => {
                assert_eq!(request_id, "v1");
                assert_eq!(variables.len(), 1);
                assert_eq!(variables[0].name, "df");
                assert_eq!(variables[0].shape.as_deref(), Some("(10, 2)"));
                assert_eq!(
                    variables[0].columns,
                    vec![
                        ("id".into(), "int64".into()),
                        ("name".into(), "object".into())
                    ]
                );
            }
            other => bail!("unexpected event: {other:?}"),
        }

        worker.complete_with_deadline("c1", "df.des", 0, 6, Duration::from_secs(8), None)?;
        match receiver.recv_timeout(Duration::from_secs(5))? {
            WorkerEvent::Completions { request_id, items } => {
                assert_eq!(request_id, "c1");
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].label, "describe");
                assert_eq!(items[0].source, "runtime");
            }
            other => bail!("unexpected event: {other:?}"),
        }

        worker.execute("r1", "input('Name: ')")?;
        match receiver.recv_timeout(Duration::from_secs(5))? {
            WorkerEvent::StdinRequest {
                run,
                prompt,
                password,
            } => {
                assert_eq!(run, "r1");
                assert_eq!(prompt, "Name: ");
                assert!(!password);
            }
            other => bail!("unexpected event: {other:?}"),
        }
        worker.stdin_reply("r1", "Ada")?;
        assert!(matches!(
            receiver.recv_timeout(Duration::from_secs(5))?,
            WorkerEvent::Output { run, output } if run == "r1" && output.text.as_deref() == Some("Ada")
        ));
        assert!(matches!(
            receiver.recv_timeout(Duration::from_secs(5))?,
            WorkerEvent::Finished { run, outcome: Outcome::Succeeded, rss_bytes: Some(8192) } if run == "r1"
        ));

        worker.widget_update("slider-1", &json!(42))?;
        assert!(matches!(
            receiver.recv_timeout(Duration::from_secs(5))?,
            WorkerEvent::Output { run, output } if run == "w" && output.text.as_deref() == Some("slider-1=42")
        ));

        let conn = json!({"type": "sqlite", "path": ":memory:"});
        worker.execute_sql("sql-1", "SELECT 1", Some(&conn), Some("res"))?;
        assert!(matches!(
            receiver.recv_timeout(Duration::from_secs(5))?,
            WorkerEvent::Output { run, output } if run == "sql-1" && output.text.as_deref() == Some("sql:SELECT 1:into=res")
        ));
        assert!(matches!(
            receiver.recv_timeout(Duration::from_secs(5))?,
            WorkerEvent::Finished { run, outcome: Outcome::Succeeded, rss_bytes: Some(16384) } if run == "sql-1"
        ));

        worker.introspect_schema_with_deadline("s1", Some(&conn), Duration::from_secs(10), None)?;
        match receiver.recv_timeout(Duration::from_secs(5))? {
            WorkerEvent::Schema {
                request_id,
                tables,
                error,
            } => {
                assert_eq!(request_id, "s1");
                assert!(error.is_none());
                assert_eq!(tables.len(), 1);
                assert_eq!(tables[0].name, "users");
                assert_eq!(tables[0].columns[0].name, "id");
                assert_eq!(tables[0].columns[0].dtype, "INTEGER");
            }
            other => bail!("unexpected event: {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn trickle_partial_startup_frame_cannot_extend_single_absolute_deadline() -> Result<()> {
        let trickle_script = r#"
import socket, sys, time

payload = b'{"event":"ready","version":2,"pid":123,"python_version":"3.12.0","rss_bytes":1024}\n'
with socket.socket(fileno=int(sys.argv[1])) as sock:
    for byte in payload:
        sock.sendall(bytes([byte]))
        time.sleep(0.05)
"#;
        let cwd = tempfile::tempdir()?;
        let python = crate::python::resolve_python(None, cwd.path())?;
        let (sender, _receiver) = mpsc::channel();
        let started = Instant::now();
        let deadline = started + Duration::from_millis(300);
        let err = Worker::start_with_script_deadline(
            &python,
            cwd.path(),
            trickle_script,
            deadline,
            sender,
        )
        .err()
        .expect("trickle startup frame must time out at the single absolute deadline");
        let elapsed = started.elapsed();
        assert!(
            format!("{err:#}").contains("timed out"),
            "unexpected error: {err:#}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "trickle partial startup frame stretched deadline to {elapsed:?}"
        );

        // Also verify ready + immediate follow-up event in one packet preserves buffered bytes!
        let coalesced_script = r#"
import json, os, socket, sys

with socket.socket(fileno=int(sys.argv[1])) as sock:
    combined = (
        json.dumps({"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024})
        + "\n"
        + json.dumps({"event": "variables", "request_id": "v-coalesced", "variables": []})
        + "\n"
    ).encode("utf-8")
    sock.sendall(combined)
    with sock.makefile("rb") as ch:
        ch.readline()
"#;
        let (tx2, rx2) = mpsc::channel();
        let _worker = Worker::start_with_script(&python, cwd.path(), coalesced_script, tx2)?;
        assert!(matches!(
            rx2.recv_timeout(Duration::from_secs(5))?,
            WorkerEvent::Variables { request_id, .. } if request_id == "v-coalesced"
        ));
        Ok(())
    }

    #[test]
    fn colab_worker_launch_preserves_absolute_deadline_across_interpreter_lookup() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let cwd = tempfile::tempdir()?;
        let marker = cwd.path().join("spawned.marker");
        let sentinel_python = cwd.path().join("fake-python");
        std::fs::write(
            &sentinel_python,
            format!(
                "#!/bin/sh\necho spawned > \"{}\"\nexit 0\n",
                marker.display()
            ),
        )?;
        std::fs::set_permissions(&sentinel_python, std::fs::Permissions::from_mode(0o700))?;

        let connect = serde_json::json!({"command": "connect", "runtime_name": "runtimes/t1"});
        let (tx, _rx) = mpsc::channel();
        // Deadline is 80ms from now, while interpreter lookup consumes 130ms.
        // Because the absolute deadline is clamped BEFORE lookup and re-checked BEFORE spawn,
        // `start_colab_with_deadline_and_lookup` MUST fail immediately and NEVER spawn the child!
        let deadline = Instant::now() + Duration::from_millis(80);
        let err = Worker::start_colab_with_deadline_and_lookup(
            &sentinel_python,
            cwd.path(),
            &connect,
            deadline,
            || {
                thread::sleep(Duration::from_millis(130));
                None
            },
            tx,
        )
        .err()
        .expect("expired deadline after interpreter lookup must fail before spawning");
        assert!(
            format!("{err:#}").contains("timed out"),
            "unexpected error: {err:#}"
        );
        assert!(
            !marker.exists(),
            "worker process must NEVER be spawned after absolute deadline expired during lookup"
        );

        // Also verify `launch_with_deadline` rejects an already-expired deadline for Local too.
        let (tx2, _rx2) = mpsc::channel();
        let err_local = Worker::launch_with_deadline(
            &sentinel_python,
            cwd.path(),
            &crate::colab::KernelBackend::Local,
            false,
            false,
            Instant::now() - Duration::from_millis(1),
            tx2,
        )
        .err()
        .expect("expired deadline must reject local worker launch before spawn");
        assert!(format!("{err_local:#}").contains("timed out"));
        assert!(!marker.exists());
        Ok(())
    }

    #[test]
    fn worker_inspection_rpcs_serialize_timeout_ms() -> Result<()> {
        let mock_script = r#"
import json, os, socket, sys

def send(sock, obj):
    sock.sendall((json.dumps(obj) + "\n").encode("utf-8"))

with socket.socket(fileno=int(sys.argv[1])) as sock:
    send(sock, {"event": "ready", "version": 1, "pid": os.getpid(), "python_version": "3.12.9"})
    with sock.makefile("rb") as ch:
        while line := ch.readline():
            msg = json.loads(line)
            cmd = msg["command"]
            t_ms = msg.get("timeout_ms")
            if cmd == "inspect_vars":
                send(sock, {
                    "event": "variables",
                    "request_id": msg["request_id"],
                    "variables": [{"name": f"t={t_ms}", "type_name": "int", "preview": "1"}],
                })
            elif cmd == "complete":
                send(sock, {
                    "event": "completions",
                    "request_id": msg["request_id"],
                    "items": [{"label": f"t={t_ms}", "kind": "text", "source": "runtime"}],
                })
            elif cmd == "introspect_schema":
                send(sock, {
                    "event": "schema",
                    "request_id": msg["request_id"],
                    "tables": [{"name": f"t={t_ms}", "columns": []}],
                })
"#;
        let cwd = tempfile::tempdir()?;
        let python = crate::python::resolve_python(None, cwd.path())?;
        let (sender, receiver) = mpsc::channel();
        let worker = Worker::start_with_script(&python, cwd.path(), mock_script, sender)?;

        worker.inspect_vars_with_deadline("v-t", Duration::from_secs(8), None)?;
        match receiver.recv_timeout(Duration::from_secs(5))? {
            WorkerEvent::Variables {
                request_id,
                variables,
            } => {
                assert_eq!(request_id, "v-t");
                assert_eq!(variables[0].name, "t=8000");
            }
            other => bail!("unexpected event: {other:?}"),
        }

        worker.complete_with_deadline("c-t", "x.", 0, 2, Duration::from_secs(8), None)?;
        match receiver.recv_timeout(Duration::from_secs(5))? {
            WorkerEvent::Completions { request_id, items } => {
                assert_eq!(request_id, "c-t");
                assert_eq!(items[0].label, "t=8000");
            }
            other => bail!("unexpected event: {other:?}"),
        }

        worker.introspect_schema_with_deadline("s-t", None, Duration::from_secs(10), None)?;
        match receiver.recv_timeout(Duration::from_secs(5))? {
            WorkerEvent::Schema {
                request_id,
                tables,
                error,
            } => {
                assert_eq!(request_id, "s-t");
                assert!(error.is_none());
                assert_eq!(tables[0].name, "t=10000");
            }
            other => bail!("unexpected event: {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn inspection_socket_write_with_deadline_aborts_and_flags_partial_frame() -> Result<()> {
        let cwd = tempfile::tempdir()?;
        let python = crate::python::resolve_python(None, cwd.path())?;
        let log_path = cwd.path().join("cmds.log");
        // Ready worker pauses reading for 400ms so a large completion frame fills the kernel
        // socket buffer and stalls mid-write past the 100ms deadline!
        let mock_script = format!(
            r#"
import json, os, socket, sys, time

with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({{"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.9"}}) + "\n").encode("utf-8"))
    time.sleep(0.4)
    with sock.makefile("rb") as ch:
        for line in ch:
            if not line.endswith(b"\n"):
                continue
            try:
                msg = json.loads(line)
            except Exception:
                continue
            with open(r"{}", "a") as fh:
                fh.write(msg.get("command", "") + "\n")
"#,
            log_path.display()
        );
        let (sender, _receiver) = mpsc::channel();
        let worker = Worker::start_with_script(&python, cwd.path(), &mock_script, sender)?;

        let huge_code = "x".repeat(512 * 1024);
        let started = Instant::now();
        let err = worker
            .complete_with_deadline(
                "c-slow",
                &huge_code,
                0,
                1,
                Duration::from_secs(8),
                Some(Instant::now() + Duration::from_millis(100)),
            )
            .expect_err("large write to paused reader must time out at 100ms deadline");
        let elapsed = started.elapsed();
        assert!(err.is_timed_out(), "expected timed_out=true, got {err:?}");
        assert!(
            err.is_partial_write(),
            "expected partial_write=true after filling socket buffer, got {err:?}"
        );
        assert!(
            elapsed < Duration::from_millis(350),
            "write must abort near 100ms deadline, took {elapsed:?}"
        );

        // Immediately sever the socket so the partial frame cannot complete into Python.
        worker.shutdown_socket();
        drop(worker);

        let logged = std::fs::read_to_string(&log_path).unwrap_or_default();
        assert!(
            logged.trim().is_empty(),
            "expired partial completion frame must NEVER reach Python, saw: {logged}"
        );
        Ok(())
    }

    #[test]
    fn inspection_socket_write_aborts_near_deadline_against_slow_draining_reader() -> Result<()> {
        let cwd = tempfile::tempdir()?;
        let python = crate::python::resolve_python(None, cwd.path())?;
        let log_path = cwd.path().join("slow_drain.log");
        // Reproduce Astra Ultra's exact macOS socket scenario: 16 KiB socket buffer, 65 KiB
        // completion frame, slow reader draining 16 KiB every 95ms, 260ms absolute deadline!
        let mock_script = format!(
            r#"
import json, os, socket, sys, time

with socket.socket(fileno=int(sys.argv[1])) as sock:
    try:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 16 * 1024)
    except OSError:
        pass
    sock.sendall((json.dumps({{"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.9"}}) + "\n").encode("utf-8"))
    buf = bytearray()
    while True:
        time.sleep(0.095)
        chunk = sock.recv(16 * 1024)
        if not chunk:
            break
        buf.extend(chunk)
        if b"\n" in buf:
            with open(r"{}", "a") as fh:
                fh.write("FULL_FRAME\n")
            break
"#,
            log_path.display()
        );
        let (sender, _receiver) = mpsc::channel();
        let worker = Worker::start_with_script(&python, cwd.path(), &mock_script, sender)?;
        worker.set_send_buf_size_for_test(16 * 1024)?;

        let frame_code = "x".repeat(65 * 1024);
        let started = Instant::now();
        let err = worker
            .complete_with_deadline(
                "c-slow-drain",
                &frame_code,
                0,
                1,
                Duration::from_secs(8),
                Some(started + Duration::from_millis(260)),
            )
            .expect_err("slow-draining 16 KiB/95ms reader must time out near 260ms deadline");
        let elapsed = started.elapsed();
        assert!(err.is_timed_out(), "expected timed_out=true, got {err:?}");
        assert!(
            err.is_partial_write(),
            "expected partial_write=true after partial progress, got {err:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(200) && elapsed < Duration::from_millis(480),
            "write must fail near 260ms deadline, took {elapsed:?}"
        );

        worker.shutdown_socket();
        drop(worker);

        let logged = std::fs::read_to_string(&log_path).unwrap_or_default();
        assert!(
            logged.trim().is_empty(),
            "slow reader must NEVER receive the full frame after deadline expiry, saw: {logged}"
        );
        Ok(())
    }

    #[test]
    fn worker_inspection_rpcs_with_deadline_emit_deadline_offset_ms() -> Result<()> {
        let mock_script = r#"
import json, os, socket, sys

def send(sock, obj):
    sock.sendall((json.dumps(obj) + "\n").encode("utf-8"))

with socket.socket(fileno=int(sys.argv[1])) as sock:
    send(sock, {"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.9"})
    with sock.makefile("rb") as ch:
        while line := ch.readline():
            msg = json.loads(line)
            cmd = msg["command"]
            t_ms = msg.get("timeout_ms")
            off_ms = msg.get("deadline_offset_ms")
            tag = f"t={t_ms}|o={off_ms}"
            if cmd == "inspect_vars":
                send(sock, {
                    "event": "variables",
                    "request_id": msg["request_id"],
                    "variables": [{"name": tag, "type_name": "int", "preview": "1"}],
                })
            elif cmd == "complete":
                send(sock, {
                    "event": "completions",
                    "request_id": msg["request_id"],
                    "items": [{"label": tag, "kind": "text", "source": "runtime"}],
                })
            elif cmd == "introspect_schema":
                send(sock, {
                    "event": "schema",
                    "request_id": msg["request_id"],
                    "tables": [{"name": tag, "columns": []}],
                })
"#;
        let cwd = tempfile::tempdir()?;
        let python = crate::python::resolve_python(None, cwd.path())?;
        let (sender, receiver) = mpsc::channel();
        let worker = Worker::start_with_script(&python, cwd.path(), mock_script, sender)?;

        // Wait briefly after `ready` so `deadline_offset_ms` is measurably larger than `timeout_ms`.
        thread::sleep(Duration::from_millis(30));

        let parse_tag = |tag: &str| -> (u64, f64) {
            let mut parts = tag.split('|');
            let t: u64 = parts
                .next()
                .unwrap()
                .strip_prefix("t=")
                .unwrap()
                .parse()
                .unwrap();
            let o: f64 = parts
                .next()
                .unwrap()
                .strip_prefix("o=")
                .unwrap()
                .parse()
                .unwrap();
            (t, o)
        };

        let dl1 = Instant::now() + Duration::from_millis(500);
        worker
            .inspect_vars_with_deadline("v-off", Duration::from_secs(8), Some(dl1))
            .unwrap();
        match receiver.recv_timeout(Duration::from_secs(5))? {
            WorkerEvent::Variables {
                request_id,
                variables,
            } => {
                assert_eq!(request_id, "v-off");
                let (t, o) = parse_tag(&variables[0].name);
                assert!((1..=500).contains(&t), "unexpected timeout_ms: {t}");
                assert!(
                    o >= 520.0,
                    "expected ready-anchored deadline_offset_ms >= 520, got {o}"
                );
            }
            other => bail!("unexpected event: {other:?}"),
        }

        let dl2 = Instant::now() + Duration::from_millis(500);
        worker
            .complete_with_deadline("c-off", "x.", 0, 2, Duration::from_secs(8), Some(dl2))
            .unwrap();
        match receiver.recv_timeout(Duration::from_secs(5))? {
            WorkerEvent::Completions { request_id, items } => {
                assert_eq!(request_id, "c-off");
                let (t, o) = parse_tag(&items[0].label);
                assert!((1..=500).contains(&t), "unexpected timeout_ms: {t}");
                assert!(
                    o >= 520.0,
                    "expected ready-anchored deadline_offset_ms >= 520, got {o}"
                );
            }
            other => bail!("unexpected event: {other:?}"),
        }

        let dl3 = Instant::now() + Duration::from_millis(500);
        worker
            .introspect_schema_with_deadline("s-off", None, Duration::from_secs(10), Some(dl3))
            .unwrap();
        match receiver.recv_timeout(Duration::from_secs(5))? {
            WorkerEvent::Schema {
                request_id,
                tables,
                error,
            } => {
                assert_eq!(request_id, "s-off");
                assert!(error.is_none());
                let (t, o) = parse_tag(&tables[0].name);
                assert!((1..=500).contains(&t), "unexpected timeout_ms: {t}");
                assert!(
                    o >= 520.0,
                    "expected ready-anchored deadline_offset_ms >= 520, got {o}"
                );
            }
            other => bail!("unexpected event: {other:?}"),
        }

        // Verify signed negative offset when a deadline precedes `ready_at`.
        let ready = Instant::now();
        let earlier = ready - Duration::from_millis(75);
        let neg = deadline_offset_ms(earlier, ready);
        assert!(
            (-85.0..=-70.0).contains(&neg),
            "expected negative offset near -75ms, got {neg}"
        );
        Ok(())
    }

    #[test]
    fn nonblocking_stalled_inspection_write_does_not_disconnect_event_reader_or_lose_partial_frames()
    -> Result<()> {
        let cwd = tempfile::tempdir()?;
        let python = crate::python::resolve_python(None, cwd.path())?;
        // 16 KiB socket buffer + 65 KiB completion frame so the writer stays in nonblocking mode
        // (`O_NONBLOCK` shared with the event reader fd!) across multiple `WouldBlock`/`poll` cycles.
        // While the writer is actively stalled in nonblocking mode, the worker emits a valid event
        // in TWO split chunks (exercising partial-frame preservation across `WouldBlock`) and then
        // drains the 65 KiB completion frame and answers a follow-up `inspect_vars` RPC!
        let mock_script = r#"
import json, os, socket, sys, time

with socket.socket(fileno=int(sys.argv[1])) as sock:
    try:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 16 * 1024)
    except OSError:
        pass
    sock.sendall((json.dumps({"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.9"}) + "\n").encode("utf-8"))
    # Wait briefly so Rust fills the 16 KiB send buffer and stalls inside nonblocking write_json_with_deadline.
    time.sleep(0.05)
    split_event = (json.dumps({
        "event": "output",
        "run": "run-live-during-nonblock",
        "output": {"type": "stdout", "name": "stdout", "text": "intact-across-wouldblock"},
    }) + "\n").encode("utf-8")
    mid = len(split_event) // 2
    sock.sendall(split_event[:mid])
    time.sleep(0.05)
    sock.sendall(split_event[mid:])

    buf = bytearray()
    while b"\n" not in buf:
        time.sleep(0.04)
        chunk = sock.recv(16 * 1024)
        if not chunk:
            sys.exit(0)
        buf.extend(chunk)
    line, _, rest = buf.partition(b"\n")
    msg = json.loads(line)
    assert msg["command"] == "complete"
    sock.sendall((json.dumps({
        "event": "completions",
        "request_id": msg["request_id"],
        "items": [{"label": "still_alive", "kind": "text", "source": "runtime"}],
    }) + "\n").encode("utf-8"))

    buf = bytearray(rest)
    while b"\n" not in buf:
        chunk = sock.recv(4096)
        if not chunk:
            sys.exit(0)
        buf.extend(chunk)
    line2, _, _ = buf.partition(b"\n")
    msg2 = json.loads(line2)
    assert msg2["command"] == "inspect_vars"
    sock.sendall((json.dumps({
        "event": "variables",
        "request_id": msg2["request_id"],
        "variables": [{"name": "healthy", "type_name": "int", "preview": "1"}],
    }) + "\n").encode("utf-8"))
    # Hold socket open until Rust initiates clean shutdown.
    sock.recv(16)
"#;
        let (sender, receiver) = mpsc::channel();
        let worker = Worker::start_with_script(&python, cwd.path(), mock_script, sender)?;
        worker.set_send_buf_size_for_test(16 * 1024)?;

        let frame_code = "x".repeat(65 * 1024);
        worker
            .complete_with_deadline(
                "c-nonblock-reader",
                &frame_code,
                0,
                1,
                Duration::from_secs(8),
                Some(Instant::now() + Duration::from_secs(4)),
            )
            .expect("stalled nonblocking inspection write should finish cleanly as socket drains");

        let first = receiver.recv_timeout(Duration::from_secs(5))?;
        match first {
            WorkerEvent::Output { run, output } => {
                assert_eq!(run, "run-live-during-nonblock");
                assert_eq!(output.text.as_deref(), Some("intact-across-wouldblock"));
            }
            other => bail!("expected Output event intact across WouldBlock, got: {other:?}"),
        }

        let second = receiver.recv_timeout(Duration::from_secs(5))?;
        match second {
            WorkerEvent::Completions { request_id, items } => {
                assert_eq!(request_id, "c-nonblock-reader");
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].label, "still_alive");
            }
            other => bail!("expected Completions event, got: {other:?}"),
        }

        // Worker MUST remain connected and healthy for follow-up RPCs (NO Disconnected event!).
        worker.inspect_vars_with_deadline("v-after-nonblock", Duration::from_secs(8), None)?;
        let third = receiver.recv_timeout(Duration::from_secs(5))?;
        match third {
            WorkerEvent::Variables {
                request_id,
                variables,
            } => {
                assert_eq!(request_id, "v-after-nonblock");
                assert_eq!(variables.len(), 1);
                assert_eq!(variables[0].name, "healthy");
            }
            other => bail!("expected follow-up Variables event on healthy worker, got: {other:?}"),
        }

        // Clean shutdown must wake `poll(POLLIN)` and join the reader thread promptly.
        let stop_started = Instant::now();
        worker.shutdown_socket();
        drop(worker);
        assert!(
            stop_started.elapsed() < Duration::from_secs(2),
            "clean worker shutdown hung in event reader"
        );
        Ok(())
    }
}
