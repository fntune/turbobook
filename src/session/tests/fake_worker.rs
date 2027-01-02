//! Reusable fake Python worker fixture for session orchestration tests.
//!
//! Replaces dozens of inline raw-string Python socket scripts with a single
//! real-process `Worker` driver: preset behaviors (`silent`, `stalled`,
//! `slow_exit`, `exit_after_ready`) plus an interactive Rust-side peer
//! (`FakeWorker::connect`) bridged over a tiny Unix-socket relay.

use super::*;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};

const SILENT_SCRIPT: &str = r#"
import json, os, socket, sys
with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}) + "\n").encode("utf-8"))
    with sock.makefile("rb") as ch:
        while ch.readline():
            pass
"#;

const STALLED_SCRIPT: &str = r#"
import json, os, socket, sys, time
sock = socket.socket(fileno=int(sys.argv[1]))
sock.sendall((json.dumps({"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}) + "\n").encode("utf-8"))
time.sleep(30)
"#;

const EXIT_AFTER_READY_SCRIPT: &str = r#"
import json, os, socket, sys, time
with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}) + "\n").encode("utf-8"))
    time.sleep(0.05)
"#;

fn relay_script(relay_path: &Path, ready_json: &str, slow_exit_ms: u64) -> String {
    format!(
        r#"
import os, select, socket, sys, time
fd_sock = socket.socket(fileno=int(sys.argv[1]))
relay = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
relay.connect({relay_path:?})
ready = {ready_json:?}.replace("__PID__", str(os.getpid()))
fd_sock.sendall((ready + "\n").encode("utf-8"))
try:
    while True:
        r, _, _ = select.select([fd_sock, relay], [], [])
        if fd_sock in r:
            data = fd_sock.recv(65536)
            if not data:
                break
            relay.sendall(data)
        if relay in r:
            data = relay.recv(65536)
            if not data:
                break
            fd_sock.sendall(data)
except OSError:
    pass
finally:
    if {slow_exit_ms} > 0:
        time.sleep({slow_exit_ms} / 1000.0)
    try:
        relay.close()
    except OSError:
        pass
    try:
        fd_sock.close()
    except OSError:
        pass
"#,
        relay_path = relay_path.to_string_lossy().as_ref(),
        ready_json = ready_json,
        slow_exit_ms = slow_exit_ms,
    )
}

pub(super) fn test_python(cwd: &Path) -> PathBuf {
    client::resolve_python(None, cwd).expect("resolve Python for FakeWorker")
}

pub(super) struct FakeWorker;

impl FakeWorker {
    /// Worker that announces ready (v2) and silently drains incoming commands until closed.
    pub(super) fn silent(cwd: &Path, sink: Sender<WorkerEvent>) -> Worker {
        let py = test_python(cwd);
        Worker::start_with_script(&py, cwd, SILENT_SCRIPT, sink).expect("start silent FakeWorker")
    }

    /// Worker that announces ready (v2) and never reads FD 3, allowing `SO_SNDBUF` backpressure.
    pub(super) fn stalled(cwd: &Path, sink: Sender<WorkerEvent>) -> Worker {
        let py = test_python(cwd);
        Worker::start_with_script(&py, cwd, STALLED_SCRIPT, sink).expect("start stalled FakeWorker")
    }

    /// Worker that announces ready (v2) and exits immediately.
    pub(super) fn exit_after_ready(cwd: &Path, sink: Sender<WorkerEvent>) -> Worker {
        let py = test_python(cwd);
        Worker::start_with_script(&py, cwd, EXIT_AFTER_READY_SCRIPT, sink)
            .expect("start exit_after_ready FakeWorker")
    }

    /// Worker that drains until EOF, then sleeps `sleep_ms` before exiting.
    pub(super) fn slow_exit(cwd: &Path, sink: Sender<WorkerEvent>, sleep_ms: u64) -> Worker {
        let py = test_python(cwd);
        let script = format!(
            r#"
import json, os, socket, sys, time
with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendall((json.dumps({{"event": "ready", "version": 2, "pid": os.getpid(), "python_version": "3.12.0", "rss_bytes": 1024}}) + "\n").encode("utf-8"))
    with sock.makefile("rb") as ch:
        while ch.readline():
            pass
time.sleep({sleep_ms} / 1000.0)
"#
        );
        Worker::start_with_script(&py, cwd, &script, sink).expect("start slow_exit FakeWorker")
    }

    /// Interactive worker bridged to a Rust-side [`FakeWorkerPeer`].
    pub(super) fn connect(cwd: &Path, sink: Sender<WorkerEvent>) -> (Worker, FakeWorkerPeer) {
        Self::connect_custom(
            cwd,
            sink,
            r#"{"event":"ready","version":2,"pid":__PID__,"python_version":"3.12.0","rss_bytes":1024}"#,
            0,
        )
    }

    /// Interactive worker with a custom ready JSON payload and/or slow-exit delay.
    pub(super) fn connect_custom(
        cwd: &Path,
        sink: Sender<WorkerEvent>,
        ready_json: &str,
        slow_exit_ms: u64,
    ) -> (Worker, FakeWorkerPeer) {
        let py = test_python(cwd);
        let sock_dir = tempfile::tempdir_in("/tmp").expect("short /tmp dir for relay socket");
        let sock_path = sock_dir.path().join("fw.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind FakeWorker relay socket");
        let (peer_tx, peer_rx) = mpsc::sync_channel(1);
        let accept_thread = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept FakeWorker relay");
            let _ = peer_tx.send(stream);
        });
        let script = relay_script(&sock_path, ready_json, slow_exit_ms);
        let worker =
            Worker::start_with_script(&py, cwd, &script, sink).expect("start interactive worker");
        let stream = peer_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("FakeWorker relay connection");
        let _ = accept_thread.join();
        let writer = stream.try_clone().expect("clone relay writer");
        let reader = BufReader::new(stream);
        (
            worker,
            FakeWorkerPeer {
                reader,
                writer,
                _sock_dir: sock_dir,
            },
        )
    }
}

pub(super) struct FakeWorkerSender {
    writer: UnixStream,
}

impl FakeWorkerSender {
    pub(super) fn send(&mut self, event: Value) {
        let mut line = serde_json::to_vec(&event).expect("encode FakeWorker event");
        line.push(b'\n');
        self.writer
            .write_all(&line)
            .expect("write FakeWorker event");
        self.writer.flush().expect("flush FakeWorker event");
    }
}

pub(super) struct FakeWorkerPeer {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    _sock_dir: tempfile::TempDir,
}

impl FakeWorkerPeer {
    pub(super) fn recv_cmd(&mut self) -> Value {
        self.try_recv_cmd(Duration::from_secs(5))
            .expect("timed out waiting for worker command")
    }

    pub(super) fn try_recv_cmd(&mut self, timeout: Duration) -> Option<Value> {
        self.reader
            .get_ref()
            .set_read_timeout(Some(timeout))
            .expect("set relay read timeout");
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(serde_json::from_str(&line).expect("decode worker command JSON")),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                None
            }
            Err(_) => None,
        }
    }

    pub(super) fn send(&mut self, event: Value) {
        let mut line = serde_json::to_vec(&event).expect("encode FakeWorker event");
        line.push(b'\n');
        self.writer
            .write_all(&line)
            .expect("write FakeWorker event");
        self.writer.flush().expect("flush FakeWorker event");
    }

    pub(super) fn spawn_responder(
        mut self,
        mut handler: impl FnMut(Value, &mut FakeWorkerSender) + Send + 'static,
    ) -> FakeWorkerResponder {
        let log = Arc::new(Mutex::new(Vec::new()));
        let log_bg = log.clone();
        let sock_dir = self._sock_dir;
        let _ = self.reader.get_ref().set_read_timeout(None);
        let shutdown_stream = self.writer.try_clone().expect("clone relay stream");
        let mut sender = FakeWorkerSender {
            writer: self.writer,
        };
        let handle = thread::spawn(move || {
            let _keep_dir = sock_dir;
            let mut line = String::new();
            loop {
                line.clear();
                match self.reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if let Ok(cmd) = serde_json::from_str::<Value>(&line) {
                            log_bg.lock().unwrap().push(cmd.clone());
                            handler(cmd, &mut sender);
                        }
                    }
                }
            }
        });
        FakeWorkerResponder {
            commands: log,
            shutdown_stream,
            handle: Some(handle),
        }
    }

    pub(super) fn close(self) {
        let _ = self.writer.shutdown(std::net::Shutdown::Both);
        drop(self);
    }
}

pub(super) struct FakeWorkerResponder {
    commands: Arc<Mutex<Vec<Value>>>,
    shutdown_stream: UnixStream,
    handle: Option<thread::JoinHandle<()>>,
}

impl FakeWorkerResponder {
    pub(super) fn commands(&self) -> Vec<Value> {
        self.commands.lock().unwrap().clone()
    }
}

impl Drop for FakeWorkerResponder {
    fn drop(&mut self) {
        let _ = self.shutdown_stream.shutdown(std::net::Shutdown::Both);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}
