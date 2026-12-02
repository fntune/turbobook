use crate::protocol::{Outcome, Output};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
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

#[derive(Debug)]
pub enum WorkerEvent {
    Output { run: String, output: Output },
    Finished { run: String, outcome: Outcome },
    Disconnected(String),
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Incoming {
    Ready { version: u32 },
    StartupError { message: String },
    Output { run: String, output: Output },
    Finished { run: String, outcome: Outcome },
}

#[derive(Serialize)]
#[serde(tag = "command", rename_all = "snake_case")]
enum Outgoing<'a> {
    Execute { run: &'a str, source: &'a str },
    Interrupt { run: &'a str },
}

pub struct Worker {
    child: Child,
    socket: UnixStream,
    reader: Option<JoinHandle<()>>,
    last_run: Option<String>,
}

impl Worker {
    pub fn start(python: &Path, cwd: &Path, sink: Sender<WorkerEvent>) -> Result<Self> {
        let (socket, child_socket) = UnixStream::pair().context("create Python worker socket")?;
        let fd = child_socket.as_raw_fd();
        let mut command = Command::new(python);
        command
            .current_dir(cwd)
            .args(["-u", "-c", SCRIPT, &fd.to_string()])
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
        let mut worker = Self {
            child,
            socket,
            reader: None,
            last_run: None,
        };

        let mut reader = BufReader::new(worker.socket.try_clone()?);
        worker
            .socket
            .set_read_timeout(Some(Duration::from_secs(8)))?;
        match read_message(&mut reader)
            .with_context(|| format!("wait for Python at {} to start", python.display()))?
        {
            Incoming::Ready { version: 1 } => {}
            Incoming::Ready { version } => bail!("unsupported Python worker version {version}"),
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
                            Ok(Incoming::Finished { run, outcome }) => {
                                WorkerEvent::Finished { run, outcome }
                            }
                            Ok(_) => WorkerEvent::Disconnected(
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

    pub fn execute(&mut self, run: &str, source: &str) -> Result<()> {
        self.send(&Outgoing::Execute { run, source })?;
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
    use std::sync::mpsc;

    #[test]
    fn embedded_worker_runs_outside_checkout_and_preserves_globals() -> Result<()> {
        let cwd = tempfile::tempdir()?;
        let python = crate::client::resolve_python(None, cwd.path())?;
        let (sender, receiver) = mpsc::channel();
        let mut worker = Worker::start(&python, cwd.path(), sender)?;
        worker.execute("setup", "x = 41")?;
        assert!(matches!(
            receiver.recv_timeout(Duration::from_secs(5))?,
            WorkerEvent::Finished { run, outcome: Outcome::Succeeded } if run == "setup"
        ));
        worker.execute("result", "x + 1")?;
        assert!(matches!(
            receiver.recv_timeout(Duration::from_secs(5))?,
            WorkerEvent::Output { run, output } if run == "result" && output.text.as_deref() == Some("42")
        ));
        assert!(matches!(
            receiver.recv_timeout(Duration::from_secs(5))?,
            WorkerEvent::Finished { run, outcome: Outcome::Succeeded } if run == "result"
        ));
        Ok(())
    }
}
