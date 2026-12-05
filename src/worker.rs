use crate::{
    connections::TableSchema,
    protocol::{CompletionItem, Outcome, Output, VarInfo},
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::Shutdown,
    os::{
        fd::AsRawFd,
        unix::{net::UnixStream, process::CommandExt},
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::Sender,
    thread::{self, JoinHandle},
    time::Duration,
};

const SCRIPT: &str = include_str!("../runtime/turbobook_runtime/worker.py");
const MAX_FRAME: u64 = 8 * 1024 * 1024;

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
    },
    Complete {
        request_id: &'a str,
        code: &'a str,
        line: usize,
        col: usize,
    },
    IntrospectSchema {
        request_id: &'a str,
        connection: Option<&'a Value>,
    },
    StdinReply {
        run: &'a str,
        text: Option<&'a str>,
    },
    WidgetUpdate {
        widget_id: &'a str,
        value: &'a Value,
    },
}

pub struct Worker {
    child: Child,
    socket: UnixStream,
    reader: Option<JoinHandle<()>>,
    last_run: Option<String>,
    info: WorkerInfo,
}

impl Worker {
    pub fn start(python: &Path, cwd: &Path, sink: Sender<WorkerEvent>) -> Result<Self> {
        Self::start_with_script(python, cwd, SCRIPT, sink)
    }

    /// Start the remote Google Colab bridge worker, sending the connect command over the private
    /// `socketpair` (never CLI argv) and waiting up to 35s for the remote Jupyter kernel handshake.
    pub fn start_colab(
        python: &Path,
        cwd: &Path,
        connect: &Value,
        sink: Sender<WorkerEvent>,
    ) -> Result<Self> {
        Self::start_internal(
            python,
            cwd,
            crate::colab::COLAB_SCRIPT,
            Some(connect),
            Duration::from_secs(35),
            sink,
        )
    }

    pub(crate) fn start_with_script(
        python: &Path,
        cwd: &Path,
        script: &str,
        sink: Sender<WorkerEvent>,
    ) -> Result<Self> {
        Self::start_internal(python, cwd, script, None, Duration::from_secs(8), sink)
    }

    fn start_internal(
        python: &Path,
        cwd: &Path,
        script: &str,
        initial_frame: Option<&Value>,
        startup_timeout: Duration,
        sink: Sender<WorkerEvent>,
    ) -> Result<Self> {
        let (socket, child_socket) = UnixStream::pair().context("create Python worker socket")?;
        let fd = child_socket.as_raw_fd();
        let mut command = Command::new(python);
        command
            .current_dir(cwd)
            .args(["-u", "-c", script, &fd.to_string()])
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
        let mut worker = Self {
            child,
            socket,
            reader: None,
            last_run: None,
            info: WorkerInfo {
                pid: child_pid,
                python_version: None,
                rss_bytes: None,
                extended: false,
                kernel_id: None,
            },
        };

        if let Some(frame_value) = initial_frame {
            worker
                .socket
                .set_write_timeout(Some(Duration::from_secs(5)))?;
            let mut frame = serde_json::to_vec(frame_value)?;
            frame.push(b'\n');
            (&worker.socket)
                .write_all(&frame)
                .context("send initial connect command to Colab worker")?;
        }

        let mut reader = BufReader::new(worker.socket.try_clone()?);
        worker.socket.set_read_timeout(Some(startup_timeout))?;
        match read_message(&mut reader)
            .with_context(|| format!("wait for Python at {} to start", python.display()))?
        {
            Incoming::Ready {
                version: version @ (1 | 2),
                pid,
                python_version,
                rss_bytes,
                kernel_id,
            } => {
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
        worker.socket.set_read_timeout(None)?;
        worker
            .socket
            .set_write_timeout(Some(Duration::from_secs(5)))?;
        worker.reader = Some(
            thread::Builder::new()
                .name("turbobook-python-events".into())
                .spawn(move || {
                    loop {
                        let event = match read_message(&mut reader) {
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

    pub fn execute(&mut self, run: &str, source: &str) -> Result<()> {
        self.send(&Outgoing::Execute { run, source })?;
        self.last_run = Some(run.to_owned());
        Ok(())
    }

    pub fn execute_sql(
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

    pub fn interrupt(&self) -> Result<()> {
        let run = self
            .last_run
            .as_deref()
            .context("no run has been sent to Python")?;
        self.send(&Outgoing::Interrupt { run })
    }

    pub fn inspect_vars(&self, request_id: &str) -> Result<()> {
        self.send(&Outgoing::InspectVars { request_id })
    }

    pub fn complete(&self, request_id: &str, code: &str, line: usize, col: usize) -> Result<()> {
        self.send(&Outgoing::Complete {
            request_id,
            code,
            line,
            col,
        })
    }

    pub fn introspect_schema(&self, request_id: &str, connection: Option<&Value>) -> Result<()> {
        self.send(&Outgoing::IntrospectSchema {
            request_id,
            connection,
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

    fn send(&self, request: &Outgoing<'_>) -> Result<()> {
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

fn read_message(reader: &mut impl BufRead) -> Result<Incoming> {
    let mut frame = Vec::new();
    let length = reader.take(MAX_FRAME + 1).read_until(b'\n', &mut frame)?;
    if length == 0 {
        bail!("Python worker disconnected");
    }
    if length as u64 > MAX_FRAME || frame.last() != Some(&b'\n') {
        bail!("invalid Python event frame");
    }
    serde_json::from_slice(&frame).context("decode Python event")
}

impl Drop for Worker {
    fn drop(&mut self) {
        // The child leads its own group and stays unreaped until after this signal.
        unsafe { libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL) };
        let _ = self.socket.shutdown(Shutdown::Both);
        let _ = self.child.wait();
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
        assert!(
            SCRIPT.len() < 120 * 1024,
            "embedded worker.py is {} bytes; must stay below 120 KiB safety budget",
            SCRIPT.len()
        );
    }

    #[test]
    fn embedded_worker_runs_outside_checkout_and_preserves_globals() -> Result<()> {
        let cwd = tempfile::tempdir()?;
        let python = crate::client::resolve_python(None, cwd.path())?;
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
        let python = crate::client::resolve_python(None, cwd.path())?;
        let (sender, receiver) = mpsc::channel();
        let mut worker = Worker::start_with_script(&python, cwd.path(), mock_script, sender)?;
        assert!(worker.info().extended);
        assert_eq!(worker.info().python_version.as_deref(), Some("3.12.9"));
        assert_eq!(worker.info().rss_bytes, Some(4096));

        worker.inspect_vars("v1")?;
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

        worker.complete("c1", "df.des", 0, 6)?;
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

        worker.introspect_schema("s1", Some(&conn))?;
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
}
