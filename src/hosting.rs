//! Host a notebook on an existing SSH account without exposing a TCP listener.

use crate::{
    agent_runtime::host::{self as agents, AgentCall},
    client::{self, Client},
    protocol::{Lifetime, Reply, Request},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs::File,
    io::{self, BufReader, Read, Write},
    net::Shutdown,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::Duration,
};

const HOST_PROTOCOL: u32 = 1;
const SSH_TIMEOUT: Duration = Duration::from_secs(20);

/// A host reachable by OpenSSH with the host key already present in known_hosts.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct SshConnection {
    pub destination: String,
    pub executable: PathBuf,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HostStatus {
    pub version: String,
    pub fx: Option<PathBuf>,
    pub fx_home: PathBuf,
    #[serde(default)]
    pub agents: Vec<crate::agent_runtime::AdapterConfig>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HostFxStatus {
    pub executable: PathBuf,
    pub profile: PathBuf,
    pub check: std::result::Result<String, String>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct HostSession {
    pub id: String,
    pub directory: PathBuf,
}

#[derive(Deserialize, Serialize)]
enum HostCall {
    Test,
    TestFx,
    ColabRuntimes {
        python: Option<PathBuf>,
    },
    StopColab {
        python: Option<PathBuf>,
        runtime: String,
    },
    ColabUpload {
        session: String,
        remote_path: String,
    },
    ColabDownload {
        session: String,
        remote_path: String,
    },
    Open {
        path: Option<PathBuf>,
        python: Option<PathBuf>,
    },
    Describe {
        session: String,
    },
    Agent {
        project: PathBuf,
        request: Box<AgentCall>,
    },
    Stream {
        session: String,
    },
}

#[derive(Deserialize, Serialize)]
struct HostRequest {
    version: u32,
    call: HostCall,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum HostReply<T> {
    Ok { value: T },
    Error { message: String },
}

pub(crate) struct SshTransport {
    connection: SshConnection,
    // Keep the control socket path short enough for Unix sockets on both platforms.
    control: tempfile::TempDir,
}

impl SshConnection {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.destination.is_empty()
                && !self.destination.starts_with('-')
                && self
                    .destination
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"@-_.:%[]".contains(&b)),
            "Enter an SSH host or a user@host name."
        );
        ensure!(
            self.executable.is_absolute()
                && self
                    .executable
                    .to_str()
                    .is_some_and(|path| !path.contains('\0')),
            "Enter an absolute path to the Turbobook executable on the host."
        );
        Ok(())
    }

    /// Check the server protocol and locate the host's installed fx, if available.
    pub fn test(&self) -> Result<HostStatus> {
        let host = SshTransport::new(self.clone())?;
        host.call(HostCall::Test)
    }
    pub fn test_fx(&self) -> Result<HostFxStatus> {
        SshTransport::new(self.clone())?.call(HostCall::TestFx)
    }
}

impl SshTransport {
    pub(crate) fn new(connection: SshConnection) -> Result<Self> {
        connection.validate()?;
        let control = tempfile::Builder::new()
            .prefix("tb-ssh-")
            .tempdir_in("/tmp")?;
        Ok(Self {
            connection,
            control,
        })
    }

    pub(crate) fn connection(&self) -> &SshConnection {
        &self.connection
    }

    pub(crate) fn open(&self, path: Option<&Path>, python: Option<&Path>) -> Result<HostSession> {
        self.call(HostCall::Open {
            path: path.map(Path::to_path_buf),
            python: python.map(Path::to_path_buf),
        })
    }

    pub(crate) fn describe(&self, session: &str) -> Result<HostSession> {
        self.call(HostCall::Describe {
            session: session.into(),
        })
    }

    pub(crate) fn colab_runtimes(
        &self,
        python: Option<&Path>,
    ) -> Result<Vec<crate::colab::ColabRuntime>> {
        self.call(HostCall::ColabRuntimes {
            python: python.map(Path::to_path_buf),
        })
    }

    pub(crate) fn stop_colab(&self, python: Option<&Path>, runtime: &str) -> Result<String> {
        self.call(HostCall::StopColab {
            python: python.map(Path::to_path_buf),
            runtime: runtime.into(),
        })
    }

    pub(crate) fn upload_to_colab(
        &self,
        session: &str,
        local_path: &Path,
        remote_path: String,
    ) -> Result<crate::colab::ColabTransferReport> {
        let local_path = crate::absolute(local_path)?;
        let mut file = File::open(&local_path)?;
        ensure!(file.metadata()?.is_file(), "choose a regular file");
        let mut stream = self.start(HostCall::ColabUpload {
            session: session.into(),
            remote_path,
        })?;
        io::copy(&mut file, &mut stream)?;
        stream.shutdown(Shutdown::Write)?;
        let mut report: crate::colab::ColabTransferReport =
            receive_reply(&mut BufReader::new(stream))?;
        report.local_path = local_path;
        Ok(report)
    }

    pub(crate) fn download_from_colab(
        &self,
        session: &str,
        remote_path: String,
        local_path: &Path,
    ) -> Result<crate::colab::ColabTransferReport> {
        let local_path = crate::absolute(local_path)?;
        let stream = self.start(HostCall::ColabDownload {
            session: session.into(),
            remote_path,
        })?;
        stream.shutdown(Shutdown::Write)?;
        let mut reader = BufReader::new(stream);
        let mut report: crate::colab::ColabTransferReport = receive_reply(&mut reader)?;
        let parent = local_path
            .parent()
            .context("the download path needs a parent directory")?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        let copied = io::copy(&mut reader.take(report.bytes), &mut file)?;
        ensure!(
            copied == report.bytes,
            "Colab download ended before the file arrived"
        );
        file.as_file().sync_all()?;
        file.persist(&local_path)?;
        report.local_path = local_path;
        Ok(report)
    }

    pub(crate) fn stream(&self, session: &str) -> Result<UnixStream> {
        let mut stream = self.start(HostCall::Stream {
            session: session.to_owned(),
        })?;
        read_reply::<()>(&mut stream)?;
        stream.set_read_timeout(None)?;
        Ok(stream)
    }

    fn call<T: DeserializeOwned>(&self, call: HostCall) -> Result<T> {
        let stream = self.start(call)?;
        stream.shutdown(Shutdown::Write)?;
        receive_reply(&mut BufReader::new(stream))
    }

    fn start(&self, call: HostCall) -> Result<UnixStream> {
        let timeout = match call {
            HostCall::ColabRuntimes { .. } | HostCall::StopColab { .. } => Duration::from_secs(90),
            HostCall::ColabUpload { .. } | HostCall::ColabDownload { .. } => {
                Duration::from_secs(140)
            }
            _ => SSH_TIMEOUT,
        };
        open_host_channel(self.command("__host"), call, timeout)
    }

    fn command(&self, subcommand: &str) -> Command {
        let mut command = Command::new("ssh");
        command
            .args([
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "ConnectTimeout=8",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "ForwardAgent=no",
                "-o",
                "ForwardX11=no",
                "-o",
                "ServerAliveInterval=5",
                "-o",
                "ServerAliveCountMax=2",
                "-o",
                "ControlMaster=auto",
                "-o",
                "ControlPersist=15",
                "-o",
            ])
            .arg(format!(
                "ControlPath={}",
                self.control.path().join("control").display()
            ))
            .arg("--")
            .arg(&self.connection.destination)
            .arg(format!(
                "exec {} {subcommand}",
                shell_quote(self.connection.executable.to_str().expect("validated path")),
            ));
        command
    }
}

pub(crate) enum AgentTransport {
    Local(PathBuf),
    Ssh(SshTransport),
}

impl AgentTransport {
    pub(crate) fn is_local(&self) -> bool {
        matches!(self, Self::Local(_))
    }

    fn start(&self, project: &Path, request: AgentCall) -> Result<UnixStream> {
        let call = HostCall::Agent {
            project: project.to_owned(),
            request: Box::new(request),
        };
        match self {
            Self::Local(helper) => {
                let mut command = Command::new(helper);
                command.arg("__host");
                open_host_channel(command, call, SSH_TIMEOUT)
            }
            Self::Ssh(ssh) => ssh.start(call),
        }
    }

    pub(crate) fn call<T: DeserializeOwned>(
        &self,
        project: &Path,
        request: AgentCall,
    ) -> Result<T> {
        let stream = self.start(project, request)?;
        stream.shutdown(Shutdown::Write)?;
        receive_reply(&mut BufReader::new(stream))
    }

    pub(crate) fn stream(
        &self,
        project: &Path,
        request: AgentCall,
    ) -> Result<BufReader<UnixStream>> {
        let stream = self.start(project, request)?;
        stream.shutdown(Shutdown::Write)?;
        let mut reader = BufReader::new(stream);
        receive_reply::<()>(&mut reader)?;
        reader.get_ref().set_read_timeout(None)?;
        Ok(reader)
    }
}

fn open_host_channel(
    mut command: Command,
    call: HostCall,
    timeout: Duration,
) -> Result<UnixStream> {
    let (mut stream, child_stream) = UnixStream::pair()?;
    let input = OwnedFd::from(child_stream.try_clone()?);
    let output = OwnedFd::from(child_stream);
    let mut child = command
        .stdin(Stdio::from(input))
        .stdout(Stdio::from(output))
        .stderr(Stdio::inherit())
        .spawn()
        .context("start the Turbobook host connection")?;
    // Reap each command independently of the notebook editor.
    thread::spawn(move || {
        let _ = child.wait();
    });
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(SSH_TIMEOUT))?;
    client::send(
        &mut stream,
        &HostRequest {
            version: HOST_PROTOCOL,
            call,
        },
    )?;
    Ok(stream)
}

fn shell_quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\"'\"'"))
}

fn read_reply<T: DeserializeOwned>(stream: &mut UnixStream) -> Result<T> {
    // A temporary BufReader can discard unread bytes. Keep the host handshake
    // boundary exact because the stream then carries notebook protocol frames.
    receive_reply(&mut BufReader::with_capacity(1, stream))
}

pub(crate) fn receive_reply<T: DeserializeOwned>(reader: &mut impl io::BufRead) -> Result<T> {
    let Some(reply) =
        client::receive::<HostReply<T>>(reader).context("read the Turbobook host reply")?
    else {
        bail!(
            "The notebook host closed its connection. Check the Turbobook executable and, for SSH, the host key and login."
        );
    };
    match reply {
        HostReply::Ok { value } => Ok(value),
        HostReply::Error { message } => bail!("{message}"),
    }
}

pub(crate) fn checked_reply<T: Serialize>(
    writer: &mut impl Write,
    result: Result<T>,
) -> Result<()> {
    let reply = match result {
        Ok(value) => HostReply::Ok { value },
        Err(error) => HostReply::Error {
            message: format!("{error:#}"),
        },
    };
    client::send(writer, &reply)?;
    writer.flush()?;
    Ok(())
}

pub fn run_if_requested() -> Result<bool> {
    match std::env::args_os()
        .nth(1)
        .as_deref()
        .and_then(|arg| arg.to_str())
    {
        Some("__host_agent_turn") => {
            agents::run_process()?;
            return Ok(true);
        }
        Some("__host") => {}
        _ => return Ok(false),
    }
    let mut input = BufReader::new(io::stdin());
    let Some(request) = client::receive::<HostRequest>(&mut input)? else {
        bail!("missing Turbobook host request");
    };
    let mut output = io::stdout().lock();
    if request.version != HOST_PROTOCOL {
        checked_reply::<()>(
            &mut output,
            Err(anyhow::anyhow!(
                "Incompatible Turbobook server protocol. Update the Mac app and the server to the same release."
            )),
        )?;
        return Ok(true);
    }
    match request.call {
        HostCall::Test => {
            checked_reply(
                &mut output,
                Ok(HostStatus {
                    version: env!("CARGO_PKG_VERSION").into(),
                    fx: crate::guided::fx::detect(),
                    agents: crate::agent_runtime::CliAgent::installed(),
                    fx_home: crate::state_dir()?.join("fx"),
                }),
            )?;
        }
        HostCall::TestFx => {
            let tested = || -> Result<HostFxStatus> {
                let executable =
                    crate::guided::fx::detect().context("Install fx on the SSH host.")?;
                let profile = crate::guided::fx::home()?;
                let check = crate::guided::fx::test(&executable).map_err(|error| error.to_string());
                Ok(HostFxStatus {
                    executable,
                    profile,
                    check,
                })
            };
            checked_reply(&mut output, tested())?;
        }
        HostCall::ColabRuntimes { python } => {
            checked_reply(&mut output, crate::colab::list_runtimes(python.as_deref()))?;
        }
        HostCall::StopColab { python, runtime } => {
            checked_reply(
                &mut output,
                crate::colab::delete_runtime(python.as_deref(), &runtime),
            )?;
        }
        HostCall::ColabUpload {
            session,
            remote_path,
        } => {
            let upload = || -> Result<_> {
                let client = Client::connect(None, Some(&session))?;
                let mut file = tempfile::NamedTempFile::new()?;
                io::copy(&mut input, &mut file)?;
                client.colab_upload(file.path().to_owned(), remote_path)
            };
            checked_reply(&mut output, upload())?;
        }
        HostCall::ColabDownload {
            session,
            remote_path,
        } => {
            let download = || -> Result<_> {
                let client = Client::connect(None, Some(&session))?;
                let file = tempfile::NamedTempFile::new()?;
                let mut report = client.colab_download(remote_path, file.path().to_owned())?;
                let data = File::open(file.path())?;
                report.bytes = data.metadata()?.len();
                Ok((file, data, report))
            };
            match download() {
                Ok((_file, mut data, report)) => {
                    checked_reply(&mut output, Ok(report))?;
                    relay(&mut data, &mut output)?;
                }
                Err(error) => checked_reply::<()>(&mut output, Err(error))?,
            }
        }
        HostCall::Open { path, python } => {
            checked_reply(&mut output, host_open(path.as_deref(), python.as_deref()))?
        }
        HostCall::Agent { project, request } => agents::handle(project, *request, &mut output)?,
        HostCall::Describe { session } => {
            let session = Client::connect(None, Some(&session)).and_then(host_description);
            checked_reply(&mut output, session)?;
        }
        HostCall::Stream { session } => {
            let stream = Client::connect(None, Some(&session)).and_then(|client| client.stream());
            match stream {
                Ok(mut stream) => {
                    checked_reply(&mut output, Ok(()))?;
                    let mut send = stream.try_clone()?;
                    thread::spawn(move || {
                        if let Err(error) = relay(&mut input, &mut send) {
                            eprintln!("Turbobook host input: {error}");
                        }
                        let _ = send.shutdown(Shutdown::Write);
                    });
                    relay(&mut stream, &mut output)?;
                }
                Err(error) => checked_reply::<()>(&mut output, Err(error))?,
            }
        }
    }
    Ok(true)
}

// Flush each batch so an open command channel can receive a reply without
// closing its input first. Editor attachments and event watches remain open.
pub(crate) fn relay(reader: &mut impl Read, writer: &mut impl Write) -> io::Result<()> {
    let mut packet = [0; 16 * 1024];
    loop {
        let count = match reader.read(&mut packet) {
            Ok(0) => return Ok(()),
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        writer.write_all(&packet[..count])?;
        writer.flush()?;
    }
}

fn host_open(path: Option<&Path>, python: Option<&Path>) -> Result<HostSession> {
    let client = Client::open(path, Lifetime::Headless, python)?;
    let Reply::Ok = client.call(Request::HoldSession)?.checked()? else {
        bail!("host did not confirm the persistent session");
    };
    host_description(client)
}

fn host_description(client: Client) -> Result<HostSession> {
    Ok(HostSession {
        id: client.id().into(),
        directory: client.directory()?,
    })
}
