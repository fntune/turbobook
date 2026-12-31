//! Google Colab runtime lifecycle, hybrid credential discovery, and file transfer bridge.
//!
//! The embedded Python helper (`colab_worker.py`) handles HTTPS, OAuth, and Jupyter proxy I/O.
//! It can use the installed Google Colab CLI for personal Colab sessions.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    env,
    ffi::OsString,
    fs,
    io::{ErrorKind, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{MetadataExt, PermissionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub(crate) const COLAB_FAST_API_TIMEOUT: Duration = Duration::from_secs(45);
const COLAB_DEFAULT_API_TIMEOUT: Duration = Duration::from_secs(120);
// Covers Python runtime lookup + 120s transfer budget with margin.
const COLAB_TRANSFER_API_TIMEOUT: Duration = Duration::from_secs(155);
const COLAB_OAUTH_LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

pub const COLAB_SCRIPT: &str = include_str!("../runtime/turbobook_runtime/colab_worker.py");

pub const GCLOUD_AUTH_COMMAND: &str = "gcloud auth application-default login --scopes=openid,https://www.googleapis.com/auth/userinfo.email,https://www.googleapis.com/auth/colaboratory,https://www.googleapis.com/auth/drive";

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ColabAuthStatus {
    pub authenticated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub colab_cli_available: bool,
    #[serde(default)]
    pub gcloud_available: bool,
    #[serde(default)]
    pub custom_oauth_configured: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ColabRuntimeSpec {
    #[serde(default)]
    pub variant: String,
    #[serde(default)]
    pub accelerator: String,
    #[serde(default)]
    pub shape: String,
}

impl ColabRuntimeSpec {
    pub fn cpu(high_mem: bool) -> Self {
        Self {
            variant: "VARIANT_CPU".into(),
            accelerator: "NONE".into(),
            shape: if high_mem {
                "SHAPE_HIGHMEM".into()
            } else {
                "SHAPE_STANDARD".into()
            },
        }
    }

    pub fn gpu(accelerator: &str, high_mem: bool) -> Self {
        Self {
            variant: "VARIANT_GPU".into(),
            accelerator: accelerator.to_ascii_uppercase(),
            shape: if high_mem {
                "SHAPE_HIGHMEM".into()
            } else {
                "SHAPE_STANDARD".into()
            },
        }
    }

    pub fn tpu(accelerator: &str, high_mem: bool) -> Self {
        Self {
            variant: "VARIANT_TPU".into(),
            accelerator: accelerator.to_owned(),
            shape: if high_mem {
                "SHAPE_HIGHMEM".into()
            } else {
                "SHAPE_STANDARD".into()
            },
        }
    }

    pub fn label(&self) -> String {
        format_backend_label(&self.variant, &self.accelerator, &self.shape)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ColabConnectionInfo {
    #[serde(default)]
    pub url: String,
    #[serde(
        default,
        rename = "expireTime",
        skip_serializing_if = "Option::is_none"
    )]
    pub expire_time: Option<String>,
    #[serde(default, rename = "hasToken")]
    pub has_token: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ColabRuntime {
    #[serde(default)]
    pub name: String,
    #[serde(default, rename = "runtimeSpec")]
    pub runtime_spec: ColabRuntimeSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(
        default,
        rename = "connectionInfo",
        skip_serializing_if = "Option::is_none"
    )]
    pub connection_info: Option<ColabConnectionInfo>,
}

impl ColabRuntime {
    pub fn short_id(&self) -> &str {
        self.name.strip_prefix("runtimes/").unwrap_or(&self.name)
    }

    pub fn label(&self) -> String {
        self.runtime_spec.label()
    }

    pub fn to_backend(&self) -> KernelBackend {
        KernelBackend::Colab {
            runtime_name: normalize_runtime_name(&self.name),
            variant: self.runtime_spec.variant.clone(),
            accelerator: self.runtime_spec.accelerator.clone(),
            shape: self.runtime_spec.shape.clone(),
            label: self.label(),
            kernel_id: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ColabTransferReport {
    pub direction: String,
    pub local_path: PathBuf,
    pub remote_path: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum KernelBackend {
    #[default]
    Local,
    Sandbox,
    Colab {
        runtime_name: String,
        #[serde(default)]
        variant: String,
        #[serde(default)]
        accelerator: String,
        #[serde(default)]
        shape: String,
        #[serde(default)]
        label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kernel_id: Option<String>,
    },
}

impl KernelBackend {
    pub fn is_colab(&self) -> bool {
        matches!(self, Self::Colab { .. })
    }

    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Sandbox => "sandbox",
            Self::Colab { .. } => "colab",
        }
    }

    pub fn runtime_name(&self) -> Option<&str> {
        match self {
            Self::Local | Self::Sandbox => None,
            Self::Colab { runtime_name, .. } => Some(runtime_name.as_str()),
        }
    }

    pub fn display_label(&self) -> Option<String> {
        match self {
            Self::Sandbox => Some("Local sandbox".into()),
            Self::Local => None,
            Self::Colab {
                label,
                variant,
                accelerator,
                shape,
                ..
            } => {
                if !label.is_empty() {
                    Some(label.clone())
                } else {
                    Some(format_backend_label(variant, accelerator, shape))
                }
            }
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum KernelTarget {
    Sandbox,
    Local {
        #[serde(default)]
        python: Option<PathBuf>,
    },
    ColabExisting {
        runtime_name: String,
    },
    ColabNew {
        variant: String,
        accelerator: String,
        shape: String,
    },
}

pub fn normalize_runtime_name(name: &str) -> String {
    let trimmed = name.trim().trim_start_matches('/');
    if trimmed.starts_with("runtimes/") {
        trimmed.to_owned()
    } else {
        format!("runtimes/{trimmed}")
    }
}

/// Strictly validate and normalize a Colab runtime resource name to `^runtimes/[A-Za-z0-9._~:-]+$`,
/// rejecting `.` / `..`, path traversal, query/fragment delimiters, whitespace, and control chars.
pub fn validate_runtime_name(name: &str) -> Result<String> {
    ensure!(
        !name.is_empty() && !name.chars().any(|ch| ch.is_whitespace() || ch.is_control()),
        "invalid Colab runtime name"
    );
    let stripped = name.strip_prefix("/runtimes/").map_or(name, |_| &name[1..]);
    let normalized = if stripped.starts_with("runtimes/") {
        stripped.to_owned()
    } else {
        format!("runtimes/{stripped}")
    };
    let id = normalized
        .strip_prefix("runtimes/")
        .filter(|id| {
            !matches!(*id, "" | "." | "..")
                && id.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b':')
                })
        })
        .with_context(|| format!("invalid Colab runtime name: {name:?}"))?;
    Ok(format!("runtimes/{id}"))
}

pub fn format_backend_label(variant: &str, accelerator: &str, shape: &str) -> String {
    let high_mem = shape.eq_ignore_ascii_case("SHAPE_HIGHMEM")
        || shape.eq_ignore_ascii_case("HIGHMEM")
        || shape.eq_ignore_ascii_case("high-ram");
    let accel_clean = accelerator
        .trim()
        .strip_prefix("NVIDIA_TESLA_")
        .or_else(|| accelerator.trim().strip_prefix("NVIDIA_"))
        .unwrap_or(accelerator.trim());
    let base = match variant.to_ascii_uppercase().as_str() {
        "VARIANT_GPU" | "GPU" => {
            if accel_clean.is_empty() || accel_clean.eq_ignore_ascii_case("NONE") {
                "Colab · GPU".to_owned()
            } else {
                format!("Colab · {accel_clean}")
            }
        }
        "VARIANT_TPU" | "TPU" => {
            if accel_clean.is_empty() || accel_clean.eq_ignore_ascii_case("NONE") {
                "Colab · TPU".to_owned()
            } else {
                format!("Colab · TPU {accel_clean}")
            }
        }
        _ => "Colab · CPU".to_owned(),
    };
    if high_mem {
        format!("{base} High-RAM")
    } else {
        base
    }
}

pub fn parse_accelerator_spec(input: &str, high_mem: bool) -> Result<ColabRuntimeSpec> {
    let raw = input.trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("cpu") || raw.eq_ignore_ascii_case("none") {
        return Ok(ColabRuntimeSpec::cpu(high_mem));
    }
    match raw.to_ascii_lowercase().as_str() {
        "gpu" | "t4" | "nvidia_tesla_t4" => Ok(ColabRuntimeSpec::gpu("T4", high_mem)),
        "g4" => Ok(ColabRuntimeSpec::gpu("G4", high_mem)),
        "l4" | "nvidia_l4" => Ok(ColabRuntimeSpec::gpu("L4", high_mem)),
        "v100" | "nvidia_tesla_v100" => Ok(ColabRuntimeSpec::gpu("V100", high_mem)),
        "a100" | "nvidia_tesla_a100" => Ok(ColabRuntimeSpec::gpu("A100", high_mem)),
        "h100" | "nvidia_h100" => Ok(ColabRuntimeSpec::gpu("H100", high_mem)),
        "tpu" | "v5e1" | "v5e-1" => Ok(ColabRuntimeSpec::tpu("v5e1", high_mem)),
        "v6e1" | "v6e-1" => Ok(ColabRuntimeSpec::tpu("v6e1", high_mem)),
        "v28" | "v2-8" => Ok(ColabRuntimeSpec::tpu("v28", high_mem)),
        other => bail!(
            "unsupported Colab accelerator '{other}'. Choose cpu, g4, t4, l4, a100, h100, tpu, v5e1 or v6e1. V100 and v28 require a compatible REST connection."
        ),
    }
}

pub fn parse_gpu_accelerator_spec(input: &str, high_mem: bool) -> Result<ColabRuntimeSpec> {
    let spec = parse_accelerator_spec(input, high_mem)?;
    ensure!(
        spec.variant == "VARIANT_GPU",
        "unsupported Colab GPU accelerator '{}'. Choose a GPU accelerator: gpu, g4, t4, l4, a100, h100 (or v100 on REST).",
        input.trim()
    );
    Ok(spec)
}

pub fn parse_tpu_accelerator_spec(input: &str, high_mem: bool) -> Result<ColabRuntimeSpec> {
    let spec = parse_accelerator_spec(input, high_mem)?;
    ensure!(
        spec.variant == "VARIANT_TPU",
        "unsupported Colab TPU accelerator '{}'. Choose a TPU accelerator: tpu, v5e1, v6e1 (or v28 on REST).",
        input.trim()
    );
    Ok(spec)
}

pub fn config_dir_from(override_dir: Option<OsString>, home: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(dir) = override_dir
        && !dir.is_empty()
    {
        return Ok(PathBuf::from(dir));
    }
    let home = home.context("cannot determine home directory")?;
    Ok(home.join(".config").join("turbobook"))
}

pub fn config_dir() -> Result<PathBuf> {
    config_dir_from(
        std::env::var_os("TURBOBOOK_CONFIG_DIR"),
        std::env::home_dir(),
    )
}

pub fn import_oauth_client_json(source_path: &Path) -> Result<PathBuf> {
    let dir = config_dir()?;
    import_oauth_client_json_to(source_path, &dir)
}

fn import_oauth_client_json_to(source_path: &Path, dir: &Path) -> Result<PathBuf> {
    let raw = fs::read_to_string(source_path)
        .with_context(|| format!("read OAuth client JSON from {}", source_path.display()))?;
    let parsed: Value = serde_json::from_str(&raw).context("parse Google OAuth client JSON")?;
    let section = parsed
        .get("installed")
        .or_else(|| parsed.get("web"))
        .unwrap_or(&parsed);
    let client_id = section
        .get("client_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .context("OAuth client JSON is missing installed.client_id or client_id")?;
    ensure!(!client_id.is_empty(), "invalid OAuth client_id");

    fs::create_dir_all(dir)?;
    let dest = dir.join("google-oauth.json");
    let mut tmp = tempfile::Builder::new()
        .prefix(".google-oauth.")
        .tempfile_in(dir)?;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))
        .with_context(|| {
            format!(
                "set private permissions on temp OAuth client JSON for {}",
                dest.display()
            )
        })?;
    tmp.write_all(raw.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(&dest)
        .map_err(|err| err.error)
        .with_context(|| format!("replace {}", dest.display()))?;
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("set private permissions on {}", dest.display()))?;
    let _ = fs::File::open(dir).and_then(|d| d.sync_all());
    Ok(dest)
}

pub(crate) fn installed_cli_python() -> Option<PathBuf> {
    let custom_api = env::var_os("TURBOBOOK_COLAB_API_BASE").is_some()
        || env::var_os("TURBOBOOK_COLAB_TOKEN")
            .is_some_and(|token| !token.to_string_lossy().trim().is_empty());
    installed_cli_python_from(
        env::var_os("UV_TOOL_DIR").as_deref().map(Path::new),
        env::var_os("XDG_DATA_HOME").as_deref().map(Path::new),
        env::home_dir().as_deref(),
        custom_api,
    )
}

fn installed_cli_python_from(
    tool_dir: Option<&Path>,
    data_home: Option<&Path>,
    home: Option<&Path>,
    custom_api: bool,
) -> Option<PathBuf> {
    if custom_api {
        return None;
    }
    let tools = tool_dir
        .filter(|path| path.is_absolute())
        .map(Path::to_owned)
        .or_else(|| {
            data_home
                .filter(|path| path.is_absolute())
                .map(|path| path.join("uv/tools"))
        })
        .or_else(|| {
            home.filter(|path| path.is_absolute())
                .map(|path| path.join(".local/share/uv/tools"))
        })?;
    let tool = tools.join("google-colab-cli");
    // The tool environment must belong to this user. Its Python can link to a shared install.
    if tool.metadata().ok()?.uid() != unsafe { libc::geteuid() } {
        return None;
    }
    let python = tool.join("bin/python");
    [tool.join("bin/colab"), python.clone()]
        .iter()
        .all(|path| {
            path.metadata()
                .is_ok_and(|meta| meta.is_file() && meta.mode() & 0o111 != 0)
        })
        .then_some(python)
}

fn resolve_bridge_python_with_deadline(
    python: Option<&Path>,
    deadline: Instant,
) -> Result<PathBuf> {
    if Instant::now() >= deadline {
        bail!("Colab bridge Python discovery timed out");
    }
    if let Some(installed) = installed_cli_python() {
        if Instant::now() >= deadline {
            bail!("Colab bridge Python discovery timed out");
        }
        return Ok(installed);
    }
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    match crate::client::resolve_python_with_deadline(python, &cwd, deadline) {
        Ok(resolved) => return Ok(resolved),
        Err(error) if Instant::now() >= deadline => return Err(error),
        Err(_) => {}
    }
    if let Some(candidate) = crate::client::find_python_candidate(python, &cwd) {
        return Ok(candidate);
    }
    Ok(PathBuf::from("python3"))
}

#[derive(Deserialize)]
struct ApiEnvelope {
    ok: bool,
    #[serde(default)]
    data: Value,
    #[serde(default)]
    error: Option<String>,
}

fn default_timeout_for_action(action: &str) -> Duration {
    match action {
        "auth_oauth_login" => COLAB_OAUTH_LOGIN_TIMEOUT,
        "auth_status" | "auth_logout" | "list_specs" | "list_runtimes" | "get_runtime"
        | "delete_runtime" => COLAB_FAST_API_TIMEOUT,
        "upload_file" | "download_file" => COLAB_TRANSFER_API_TIMEOUT,
        _ => COLAB_DEFAULT_API_TIMEOUT,
    }
}

/// Convert an absolute `Instant` deadline into Unix epoch milliseconds for `TB_DEADLINE_EPOCH_MS`.
pub(crate) fn deadline_epoch_ms(deadline: Instant) -> u64 {
    let remaining = deadline.saturating_duration_since(Instant::now());
    let target = SystemTime::now() + remaining;
    target
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

pub(crate) struct ChildOutput {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    pub(crate) stdin_error: Option<std::io::Error>,
}

pub(crate) enum ChildWaitError {
    TimedOut,
    Io(anyhow::Error),
}

fn set_nonblocking(fd: libc::c_int) -> Result<()> {
    // SAFETY: `fd` is a valid open pipe file descriptor owned by the caller.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error()).context("fcntl(F_GETFL) on child pipe");
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error()).context("fcntl(F_SETFL, O_NONBLOCK)");
    }
    Ok(())
}

/// Drive a child's piped stdin/stdout/stderr to completion using non-blocking `poll(2)` under a
/// single absolute deadline. Never spawns blocking `read_to_end` threads or calls `join()`, so
/// even a detached `setsid()` descendant holding stdout/stderr open cannot block timeout return.
pub(crate) fn run_child_with_deadline(
    child: &mut std::process::Child,
    pgid: Option<libc::pid_t>,
    stdin_payload: Option<&[u8]>,
    deadline: Instant,
) -> std::result::Result<ChildOutput, ChildWaitError> {
    let mut stdin_pipe = match stdin_payload {
        Some(payload) if !payload.is_empty() => child.stdin.take(),
        _ => {
            drop(child.stdin.take());
            None
        }
    };
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    if let Some(ref pipe) = stdin_pipe
        && let Err(err) = set_nonblocking(pipe.as_raw_fd())
    {
        terminate_process_group(child, pgid);
        return Err(ChildWaitError::Io(err));
    }
    if let Some(ref pipe) = stdout_pipe
        && let Err(err) = set_nonblocking(pipe.as_raw_fd())
    {
        terminate_process_group(child, pgid);
        return Err(ChildWaitError::Io(err));
    }
    if let Some(ref pipe) = stderr_pipe
        && let Err(err) = set_nonblocking(pipe.as_raw_fd())
    {
        terminate_process_group(child, pgid);
        return Err(ChildWaitError::Io(err));
    }

    let payload = stdin_payload.unwrap_or(&[]);
    let mut stdin_written = 0usize;
    let mut stdin_error: Option<std::io::Error> = None;
    let mut stdout_buf = Vec::new();
    let mut stderr_buf = Vec::new();
    let mut child_status: Option<ExitStatus> = None;
    let mut chunk = [0u8; 8192];

    loop {
        if child_status.is_none() {
            match child.try_wait() {
                Ok(Some(status)) => child_status = Some(status),
                Ok(None) => {}
                Err(err) => {
                    drop(stdin_pipe);
                    drop(stdout_pipe);
                    drop(stderr_pipe);
                    terminate_process_group(child, pgid);
                    return Err(ChildWaitError::Io(err.into()));
                }
            }
        }

        if let Some(status) = child_status
            && stdout_pipe.is_none()
            && stderr_pipe.is_none()
        {
            drop(stdin_pipe);
            return Ok(ChildOutput {
                status,
                stdout: stdout_buf,
                stderr: stderr_buf,
                stdin_error,
            });
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            drop(stdin_pipe);
            drop(stdout_pipe);
            drop(stderr_pipe);
            if child_status.is_none() {
                terminate_process_group(child, pgid);
            } else {
                kill_process_group(pgid);
            }
            return Err(ChildWaitError::TimedOut);
        }

        let mut fds = [libc::pollfd {
            fd: -1,
            events: 0,
            revents: 0,
        }; 3];
        let mut count = 0usize;
        let stdin_slot = if let Some(ref pipe) = stdin_pipe {
            fds[count] = libc::pollfd {
                fd: pipe.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            let idx = count;
            count += 1;
            Some(idx)
        } else {
            None
        };
        let stdout_slot = if let Some(ref pipe) = stdout_pipe {
            fds[count] = libc::pollfd {
                fd: pipe.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let idx = count;
            count += 1;
            Some(idx)
        } else {
            None
        };
        let stderr_slot = if let Some(ref pipe) = stderr_pipe {
            fds[count] = libc::pollfd {
                fd: pipe.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let idx = count;
            count += 1;
            Some(idx)
        } else {
            None
        };

        if count == 0 {
            thread::sleep(remaining.min(Duration::from_millis(10)));
            continue;
        }

        let poll_ms = remaining
            .min(Duration::from_millis(25))
            .as_millis()
            .clamp(1, i32::MAX as u128) as libc::c_int;
        // SAFETY: `fds[..count]` holds valid open file descriptors with `count <= 3`.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), count as libc::nfds_t, poll_ms) };
        if ready < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            drop(stdin_pipe);
            drop(stdout_pipe);
            drop(stderr_pipe);
            if child_status.is_none() {
                terminate_process_group(child, pgid);
            } else {
                kill_process_group(pgid);
            }
            return Err(ChildWaitError::Io(err.into()));
        }
        if ready == 0 {
            continue;
        }

        if let Some(idx) = stdin_slot
            && fds[idx].revents != 0
            && let Some(pipe) = stdin_pipe.as_mut()
        {
            let mut close_stdin = false;
            loop {
                if stdin_written >= payload.len() {
                    close_stdin = true;
                    break;
                }
                match pipe.write(&payload[stdin_written..]) {
                    Ok(0) => {
                        stdin_error = Some(std::io::Error::new(
                            ErrorKind::WriteZero,
                            "short write to child stdin",
                        ));
                        close_stdin = true;
                        break;
                    }
                    Ok(n) => stdin_written += n,
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                    Err(err) => {
                        stdin_error = Some(err);
                        close_stdin = true;
                        break;
                    }
                }
            }
            if close_stdin
                || (fds[idx].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
                    && stdin_written >= payload.len())
            {
                stdin_pipe = None;
            }
        }

        if let Some(idx) = stdout_slot
            && fds[idx].revents != 0
            && let Some(pipe) = stdout_pipe.as_mut()
        {
            let mut close_stdout = false;
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => {
                        close_stdout = true;
                        break;
                    }
                    Ok(n) => stdout_buf.extend_from_slice(&chunk[..n]),
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => {
                        close_stdout = true;
                        break;
                    }
                }
            }
            if close_stdout || (fds[idx].revents & libc::POLLNVAL) != 0 {
                stdout_pipe = None;
            }
        }

        if let Some(idx) = stderr_slot
            && fds[idx].revents != 0
            && let Some(pipe) = stderr_pipe.as_mut()
        {
            let mut close_stderr = false;
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => {
                        close_stderr = true;
                        break;
                    }
                    Ok(n) => stderr_buf.extend_from_slice(&chunk[..n]),
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => {
                        close_stderr = true;
                        break;
                    }
                }
            }
            if close_stderr || (fds[idx].revents & libc::POLLNVAL) != 0 {
                stderr_pipe = None;
            }
        }
    }
}

/// Invoke `colab_worker.py --api` passing `{"action", "params"}` via stdin (never argv).
pub fn call_colab_api(python: Option<&Path>, action: &str, params: Value) -> Result<Value> {
    call_colab_api_with_timeout(python, action, params, default_timeout_for_action(action))
}

/// Invoke `colab_worker.py --api` with an explicit process-group timeout.
pub fn call_colab_api_with_timeout(
    python: Option<&Path>,
    action: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value> {
    call_colab_api_with_deadline(python, action, params, Instant::now() + timeout, timeout)
}

/// Invoke `colab_worker.py --api` under a single absolute deadline (propagating `TB_DEADLINE_EPOCH_MS`).
pub(crate) fn call_colab_api_with_deadline(
    python: Option<&Path>,
    action: &str,
    params: Value,
    deadline: Instant,
    timeout: Duration,
) -> Result<Value> {
    let py = resolve_bridge_python_with_deadline(python, deadline).with_context(|| {
        if Instant::now() >= deadline {
            format!("Colab API action '{action}' timed out after {timeout:?}")
        } else {
            format!("resolve Python interpreter for Colab API action '{action}'")
        }
    })?;
    let payload = serde_json::to_vec(&json!({
        "action": action,
        "params": params,
    }))?;
    run_colab_bridge_with_deadline(&py, action, &payload, deadline, timeout)
}

fn kill_process_group(pgid: Option<libc::pid_t>) {
    if let Some(pgid) = pgid.filter(|&pgid| pgid > 0) {
        // SAFETY: child was spawned in its own process group (`process_group(0)`),
        // and `pgid > 0` ensures `-pgid` only targets that process group.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

fn terminate_process_group(child: &mut std::process::Child, pgid: Option<libc::pid_t>) {
    kill_process_group(pgid);
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
fn run_colab_bridge_with_timeout(
    py: &Path,
    action: &str,
    payload: &[u8],
    timeout: Duration,
) -> Result<Value> {
    run_colab_bridge_with_deadline(py, action, payload, Instant::now() + timeout, timeout)
}

fn run_colab_bridge_with_deadline(
    py: &Path,
    action: &str,
    payload: &[u8],
    deadline: Instant,
    timeout: Duration,
) -> Result<Value> {
    if Instant::now() >= deadline {
        bail!("Colab API action '{action}' timed out after {timeout:?}");
    }
    let deadline_ms = deadline_epoch_ms(deadline);
    let mut child = Command::new(py)
        .args(["-I", "-u", "-c", COLAB_SCRIPT, "--api"])
        .env("TB_DEADLINE_EPOCH_MS", deadline_ms.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .with_context(|| format!("launch Colab bridge with {}", py.display()))?;
    let pgid = libc::pid_t::try_from(child.id()).ok();

    let output = match run_child_with_deadline(&mut child, pgid, Some(payload), deadline) {
        Ok(output) => output,
        Err(ChildWaitError::TimedOut) => {
            bail!("Colab API action '{action}' timed out after {timeout:?}");
        }
        Err(ChildWaitError::Io(err)) => return Err(err),
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = match stdout.lines().rev().find(|line| !line.trim().is_empty()) {
        Some(line) => line,
        None => {
            if let Some(error) = output.stdin_error
                && error.kind() != ErrorKind::BrokenPipe
            {
                return Err(error)
                    .with_context(|| format!("write Colab bridge request for '{action}'"));
            }
            let err = stderr.trim();
            if err.is_empty() {
                bail!("Colab bridge exited with status {}", output.status);
            }
            bail!("Colab bridge failed: {err}");
        }
    };
    let env: ApiEnvelope = serde_json::from_str(line)
        .with_context(|| format!("decode Colab bridge reply for '{action}'"))?;
    if !env.ok {
        bail!(
            "{}",
            env.error
                .unwrap_or_else(|| format!("Colab API action '{action}' failed"))
        );
    }
    Ok(env.data)
}

pub fn auth_status(python: Option<&Path>) -> Result<ColabAuthStatus> {
    let data = call_colab_api(python, "auth_status", json!({}))?;
    Ok(serde_json::from_value(data)?)
}

pub fn auth_oauth_login(python: Option<&Path>) -> Result<Value> {
    call_colab_api(python, "auth_oauth_login", json!({}))
}

pub fn auth_logout(python: Option<&Path>) -> Result<Value> {
    call_colab_api(python, "auth_logout", json!({}))
}

pub fn list_specs(python: Option<&Path>) -> Result<Vec<ColabRuntimeSpec>> {
    #[derive(Deserialize)]
    struct SpecList {
        specs: Vec<ColabRuntimeSpec>,
    }
    let data = call_colab_api(python, "list_specs", json!({}))?;
    Ok(serde_json::from_value::<SpecList>(data)?.specs)
}

pub fn list_runtimes(python: Option<&Path>) -> Result<Vec<ColabRuntime>> {
    #[derive(Deserialize)]
    struct RuntimeList {
        runtimes: Vec<ColabRuntime>,
    }
    let data = call_colab_api(python, "list_runtimes", json!({}))?;
    Ok(serde_json::from_value::<RuntimeList>(data)?.runtimes)
}

pub fn create_runtime(python: Option<&Path>, spec: &ColabRuntimeSpec) -> Result<ColabRuntime> {
    allocate_runtime(python, spec, None).map(|(runtime, _)| runtime)
}

#[cfg(test)]
type ReleaseHook = Box<dyn FnOnce(&str) -> Result<String> + Send>;

pub(crate) struct RuntimeAllocation {
    name: String,
    created: bool,
    #[cfg(test)]
    release_hook: Option<ReleaseHook>,
}

impl RuntimeAllocation {
    #[cfg(test)]
    pub(crate) fn test_created_with_hook(
        name: impl Into<String>,
        hook: impl FnOnce(&str) -> Result<String> + Send + 'static,
    ) -> Self {
        Self {
            name: normalize_runtime_name(&name.into()),
            created: true,
            release_hook: Some(Box::new(hook)),
        }
    }

    pub(crate) fn runtime_name(&self) -> &str {
        &self.name
    }

    fn delete_target(
        &mut self,
        python: Option<&Path>,
        deadline: Option<Instant>,
    ) -> Result<String> {
        #[cfg(test)]
        if let Some(hook) = self.release_hook.take() {
            return hook(&self.name);
        }
        match deadline {
            Some(deadline) => delete_runtime_with_deadline(python, &self.name, deadline),
            None => delete_runtime(python, &self.name),
        }
    }

    /// Release a newly allocated runtime. Returns `Ok(Some(deleted_runtime_name))` ONLY after
    /// deletion is explicitly confirmed, `Ok(None)` when the allocation was not newly created,
    /// or `Err` if deletion failed.
    pub(crate) fn release_if_created(&mut self, python: Option<&Path>) -> Result<Option<String>> {
        if !self.created {
            return Ok(None);
        }
        let deleted = self.delete_target(python, None)?;
        Ok(Some(deleted))
    }

    pub(crate) fn startup_failed(
        &mut self,
        python: Option<&Path>,
        error: anyhow::Error,
    ) -> anyhow::Error {
        self.startup_failed_inner(python, error, None)
    }

    pub(crate) fn startup_failed_with_deadline(
        &mut self,
        python: Option<&Path>,
        error: anyhow::Error,
        deadline: Instant,
    ) -> anyhow::Error {
        self.startup_failed_inner(python, error, Some(deadline))
    }

    fn startup_failed_inner(
        &mut self,
        python: Option<&Path>,
        error: anyhow::Error,
        deadline: Option<Instant>,
    ) -> anyhow::Error {
        let name = self.name.clone();
        let stop_command = format!("turbobook colab stop {name}");
        if !self.created {
            return error.context(format!(
                "Colab returned runtime {name} without confirmation of a new allocation; \
                 automatic deletion was skipped because ownership was unconfirmed. \
                 Verify ownership with `turbobook colab runtimes` and, if you own it, \
                 stop it manually with `{stop_command}`."
            ));
        }
        if let Some(deadline) = deadline
            && Instant::now() >= deadline
        {
            return error.context(format!(
                "Colab runtime {name} can still be active because the request deadline expired \
                 before cleanup could run. To stop it manually, run `{stop_command}`."
            ));
        }
        match self.delete_target(python, deadline) {
            Ok(_) => error.context(format!("Stopped newly allocated Colab runtime {name}.")),
            Err(cleanup) => error.context(format!(
                "Colab runtime {name} can still be active because cleanup failed ({cleanup:#}). \
                 To stop it, run `{stop_command}`."
            )),
        }
    }
}

/// Ownership guard for a confirmed newly allocated Colab runtime until the session explicitly
/// installs the worker. If dropped before `disarm()`, releases the confirmed new allocation.
pub(crate) struct OwnedColabAllocation {
    allocation: Option<RuntimeAllocation>,
    python: Option<PathBuf>,
}

impl OwnedColabAllocation {
    pub(crate) fn new(allocation: RuntimeAllocation, python: Option<PathBuf>) -> Self {
        Self {
            allocation: Some(allocation),
            python,
        }
    }

    #[cfg(test)]
    pub(crate) fn new_with_hook(
        name: impl Into<String>,
        hook: impl FnOnce(&str) -> Result<String> + Send + 'static,
    ) -> Self {
        Self {
            allocation: Some(RuntimeAllocation::test_created_with_hook(name, hook)),
            python: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn new_unconfirmed(name: impl Into<String>) -> Self {
        Self {
            allocation: Some(RuntimeAllocation {
                name: normalize_runtime_name(&name.into()),
                created: false,
                release_hook: None,
            }),
            python: None,
        }
    }

    pub(crate) fn runtime_name(&self) -> Option<&str> {
        self.allocation
            .as_ref()
            .map(RuntimeAllocation::runtime_name)
    }

    pub(crate) fn is_created(&self) -> bool {
        self.allocation.as_ref().is_some_and(|a| a.created)
    }

    pub(crate) fn disarm(&mut self) {
        self.allocation = None;
    }

    pub(crate) fn startup_failed_with_deadline(
        mut self,
        error: anyhow::Error,
        deadline: Instant,
    ) -> anyhow::Error {
        match self.allocation.take() {
            Some(mut allocation) => {
                allocation.startup_failed_with_deadline(self.python.as_deref(), error, deadline)
            }
            None => error,
        }
    }

    /// Release the runtime if owned and newly created. Returns `Ok(Some(deleted_runtime_id))`
    /// ONLY when deletion was confirmed, `Ok(None)` if not newly created or disarmed, or `Err`.
    pub(crate) fn release(mut self) -> Result<Option<String>> {
        if let Some(mut allocation) = self.allocation.take() {
            return allocation.release_if_created(self.python.as_deref());
        }
        Ok(None)
    }
}

impl Drop for OwnedColabAllocation {
    fn drop(&mut self) {
        if let Some(mut allocation) = self.allocation.take() {
            let _ = allocation.release_if_created(self.python.as_deref());
        }
    }
}

pub(crate) struct AllocateRuntimeError {
    pub(crate) error: anyhow::Error,
    pub(crate) allocation: Option<OwnedColabAllocation>,
}

pub(crate) fn parse_allocated_runtime(
    data: &Value,
    current_runtime: Option<&str>,
    python: Option<&Path>,
) -> std::result::Result<(ColabRuntime, RuntimeAllocation), AllocateRuntimeError> {
    let runtime = data.get("runtime").unwrap_or(&Value::Null);
    let name = match runtime
        .get("name")
        .and_then(Value::as_str)
        .and_then(allocation_name)
        .context("Colab returned no usable runtime ID. Run `turbobook colab runtimes` to find it. To stop a runtime you own, run `turbobook colab stop RUNTIME_ID`.")
    {
        Ok(name) => name,
        Err(error) => {
            return Err(AllocateRuntimeError {
                error,
                allocation: None,
            });
        }
    };
    let created = data.get("created").and_then(Value::as_bool) == Some(true)
        && current_runtime != Some(name.as_str());
    let allocation = RuntimeAllocation {
        name,
        created,
        #[cfg(test)]
        release_hook: None,
    };
    match serde_json::from_value(runtime.clone()).context("Colab returned invalid runtime details")
    {
        Ok(runtime) => Ok((runtime, allocation)),
        Err(error) => Err(AllocateRuntimeError {
            error,
            allocation: Some(OwnedColabAllocation::new(
                allocation,
                python.map(Path::to_path_buf),
            )),
        }),
    }
}

pub(crate) fn allocate_runtime(
    python: Option<&Path>,
    spec: &ColabRuntimeSpec,
    current_runtime: Option<&str>,
) -> Result<(ColabRuntime, RuntimeAllocation)> {
    let deadline = Instant::now() + COLAB_DEFAULT_API_TIMEOUT;
    allocate_runtime_with_deadline(
        python,
        spec,
        current_runtime,
        deadline,
        COLAB_DEFAULT_API_TIMEOUT,
    )
    .map_err(|err| match err.allocation {
        Some(owned) => owned.startup_failed_with_deadline(err.error, deadline),
        None => err.error,
    })
}

pub(crate) fn allocate_runtime_with_deadline(
    python: Option<&Path>,
    spec: &ColabRuntimeSpec,
    current_runtime: Option<&str>,
    deadline: Instant,
    timeout: Duration,
) -> std::result::Result<(ColabRuntime, RuntimeAllocation), AllocateRuntimeError> {
    let data = match call_colab_api_with_deadline(
        python,
        "create_runtime",
        json!({
            "variant": spec.variant,
            "accelerator": spec.accelerator,
            "shape": spec.shape,
        }),
        deadline,
        timeout,
    )
    .context("Colab allocation failed. To check for an active runtime, run `turbobook colab runtimes`. To stop a runtime you own, run `turbobook colab stop RUNTIME_ID`.")
    {
        Ok(data) => data,
        Err(error) => {
            return Err(AllocateRuntimeError {
                error,
                allocation: None,
            });
        }
    };
    parse_allocated_runtime(&data, current_runtime, python)
}

fn allocation_name(name: &str) -> Option<String> {
    validate_runtime_name(name).ok()
}

/// Typed classification for `colab::probe_runtime`. Local checkpoint deletion is permitted ONLY on
/// `RuntimeProbe::ConfirmedNotFound` (never on ambiguous HTTP 503, auth, or account errors).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RuntimeProbe {
    Found(ColabRuntime),
    ConfirmedNotFound,
    AmbiguousError(String),
}

/// Parse a `get_runtime` API result into a strict `RuntimeProbe`.
///
/// Contract with `colab_worker.py`: `ConfirmedNotFound` is returned ONLY when the JSON payload
/// explicitly reports `found == false && runtime_not_found == true && runtime_name == requested`.
/// Any error envelope (including HTTP 503 `UPSTREAM_NOT_FOUND`, auth failures, or intermediate
/// account/assignment 404s) returns `AmbiguousError`.
pub fn parse_runtime_probe(
    requested_runtime_name: &str,
    api_result: Result<Value>,
) -> RuntimeProbe {
    let normalized_requested = match validate_runtime_name(requested_runtime_name) {
        Ok(name) => name,
        Err(err) => return RuntimeProbe::AmbiguousError(format!("{err:#}")),
    };
    let data = match api_result {
        Ok(data) => data,
        Err(err) => return RuntimeProbe::AmbiguousError(format!("{err:#}")),
    };
    if data.get("found").and_then(Value::as_bool) == Some(false) {
        let confirmed = data.get("runtime_not_found").and_then(Value::as_bool) == Some(true);
        let reported_name = data
            .get("runtime_name")
            .and_then(Value::as_str)
            .and_then(|name| validate_runtime_name(name).ok());
        if confirmed && reported_name.as_deref() == Some(normalized_requested.as_str()) {
            return RuntimeProbe::ConfirmedNotFound;
        }
        let message = data
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Colab runtime lookup did not confirm runtime absence")
            .to_owned();
        return RuntimeProbe::AmbiguousError(message);
    }
    let Some(rt) = data.get("runtime").filter(|v| !v.is_null()).cloned() else {
        return RuntimeProbe::AmbiguousError("get_runtime response missing runtime".into());
    };
    match serde_json::from_value::<ColabRuntime>(rt) {
        Ok(runtime) => RuntimeProbe::Found(runtime),
        Err(err) => RuntimeProbe::AmbiguousError(format!("invalid get_runtime payload: {err}")),
    }
}

pub fn probe_runtime(python: Option<&Path>, runtime_name: &str) -> RuntimeProbe {
    probe_runtime_with_deadline(
        python,
        runtime_name,
        Instant::now() + COLAB_FAST_API_TIMEOUT,
        COLAB_FAST_API_TIMEOUT,
    )
}

pub(crate) fn probe_runtime_with_deadline(
    python: Option<&Path>,
    runtime_name: &str,
    deadline: Instant,
    timeout: Duration,
) -> RuntimeProbe {
    let normalized = match validate_runtime_name(runtime_name) {
        Ok(name) => name,
        Err(err) => return RuntimeProbe::AmbiguousError(format!("{err:#}")),
    };
    let res = call_colab_api_with_deadline(
        python,
        "get_runtime",
        json!({
            "runtime_name": normalized,
        }),
        deadline,
        timeout,
    );
    parse_runtime_probe(&normalized, res)
}

pub fn get_runtime(python: Option<&Path>, runtime_name: &str) -> Result<ColabRuntime> {
    get_runtime_with_deadline(
        python,
        runtime_name,
        Instant::now() + COLAB_FAST_API_TIMEOUT,
        COLAB_FAST_API_TIMEOUT,
    )
}

pub(crate) fn get_runtime_with_deadline(
    python: Option<&Path>,
    runtime_name: &str,
    deadline: Instant,
    timeout: Duration,
) -> Result<ColabRuntime> {
    let normalized = validate_runtime_name(runtime_name)?;
    match probe_runtime_with_deadline(python, &normalized, deadline, timeout) {
        RuntimeProbe::Found(runtime) => Ok(runtime),
        RuntimeProbe::ConfirmedNotFound => {
            bail!("Colab runtime {normalized} was not found")
        }
        RuntimeProbe::AmbiguousError(message) => bail!("{message}"),
    }
}

pub(crate) fn decode_delete_runtime_receipt(
    requested_runtime_name: &str,
    data: &Value,
) -> Result<String> {
    let normalized = validate_runtime_name(requested_runtime_name)?;
    let raw_deleted = data
        .get("deleted")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .context("Colab delete_runtime response missing explicit 'deleted' runtime ID")?;
    let deleted = validate_runtime_name(raw_deleted)
        .context("Colab delete_runtime returned invalid 'deleted' runtime ID")?;
    ensure!(
        deleted == normalized,
        "Colab delete_runtime receipt mismatch: requested '{normalized}', got '{deleted}'"
    );
    Ok(deleted)
}

pub fn delete_runtime(python: Option<&Path>, runtime_name: &str) -> Result<String> {
    delete_runtime_with_deadline(
        python,
        runtime_name,
        Instant::now() + COLAB_FAST_API_TIMEOUT,
    )
}

pub(crate) fn delete_runtime_with_deadline(
    python: Option<&Path>,
    runtime_name: &str,
    deadline: Instant,
) -> Result<String> {
    let normalized = validate_runtime_name(runtime_name)?;
    let clamped_deadline = deadline.min(Instant::now() + COLAB_FAST_API_TIMEOUT);
    let data = call_colab_api_with_deadline(
        python,
        "delete_runtime",
        json!({
            "runtime_name": normalized,
        }),
        clamped_deadline,
        COLAB_FAST_API_TIMEOUT,
    )?;
    decode_delete_runtime_receipt(&normalized, &data)
}

pub fn upload_file(
    python: Option<&Path>,
    runtime_name: &str,
    local_path: &Path,
    remote_path: &str,
) -> Result<ColabTransferReport> {
    upload_file_with_deadline(
        python,
        runtime_name,
        local_path,
        remote_path,
        Instant::now() + COLAB_TRANSFER_API_TIMEOUT,
    )
}

pub(crate) fn upload_file_with_deadline(
    python: Option<&Path>,
    runtime_name: &str,
    local_path: &Path,
    remote_path: &str,
    deadline: Instant,
) -> Result<ColabTransferReport> {
    let normalized = validate_runtime_name(runtime_name)?;
    let abs_local = crate::storage::absolute(local_path)?;
    ensure!(
        abs_local.is_file(),
        "local file not found: {}",
        abs_local.display()
    );
    let data = call_colab_api_with_deadline(
        python,
        "upload_file",
        json!({
            "runtime_name": normalized,
            "local_path": abs_local.to_string_lossy(),
            "remote_path": remote_path,
        }),
        deadline,
        COLAB_TRANSFER_API_TIMEOUT,
    )?;
    Ok(ColabTransferReport {
        direction: "upload".into(),
        local_path: abs_local,
        remote_path: data
            .get("remote_path")
            .and_then(Value::as_str)
            .unwrap_or(remote_path)
            .to_owned(),
        bytes: data.get("bytes").and_then(Value::as_u64).unwrap_or(0),
    })
}

pub fn download_file(
    python: Option<&Path>,
    runtime_name: &str,
    remote_path: &str,
    local_path: &Path,
) -> Result<ColabTransferReport> {
    download_file_with_deadline(
        python,
        runtime_name,
        remote_path,
        local_path,
        Instant::now() + COLAB_TRANSFER_API_TIMEOUT,
    )
}

pub(crate) fn download_file_with_deadline(
    python: Option<&Path>,
    runtime_name: &str,
    remote_path: &str,
    local_path: &Path,
    deadline: Instant,
) -> Result<ColabTransferReport> {
    let normalized = validate_runtime_name(runtime_name)?;
    let abs_local = crate::storage::absolute(local_path)?;
    let data = call_colab_api_with_deadline(
        python,
        "download_file",
        json!({
            "runtime_name": normalized,
            "remote_path": remote_path,
            "local_path": abs_local.to_string_lossy(),
        }),
        deadline,
        COLAB_TRANSFER_API_TIMEOUT,
    )?;
    Ok(ColabTransferReport {
        direction: "download".into(),
        local_path: abs_local,
        remote_path: remote_path.trim_start_matches('/').to_owned(),
        bytes: data.get("bytes").and_then(Value::as_u64).unwrap_or(0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn install_mock_cli(tools: &Path) -> Result<PathBuf> {
        let bin = tools.join("google-colab-cli/bin");
        fs::create_dir_all(&bin)?;
        for name in ["python", "colab"] {
            let executable = bin.join(name);
            fs::write(&executable, "")?;
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
        }
        Ok(bin.join("python"))
    }

    #[test]
    fn installed_cli_python_honors_uv_tool_directory_order() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("home");
        let data_home = root.path().join("data");
        let tool_dir = root.path().join("tools");
        let default_python = install_mock_cli(&home.join(".local/share/uv/tools"))?;
        let xdg_python = install_mock_cli(&data_home.join("uv/tools"))?;
        let override_python = install_mock_cli(&tool_dir)?;

        assert_eq!(
            installed_cli_python_from(Some(&tool_dir), Some(&data_home), Some(&home), false),
            Some(override_python)
        );
        assert_eq!(
            installed_cli_python_from(
                Some(Path::new("tools")),
                Some(&data_home),
                Some(&home),
                false
            ),
            Some(xdg_python)
        );
        assert_eq!(
            installed_cli_python_from(None, Some(Path::new("data")), Some(&home), false),
            Some(default_python)
        );
        assert_eq!(
            installed_cli_python_from(Some(&tool_dir), None, None, true),
            None
        );
        Ok(())
    }

    #[test]
    fn installed_cli_python_requires_an_executable_installation() -> Result<()> {
        let root = tempfile::tempdir()?;
        let tool_dir = root.path();
        assert_eq!(
            installed_cli_python_from(Some(tool_dir), None, None, false),
            None
        );

        let python = install_mock_cli(tool_dir)?;
        let interpreter = tool_dir.join("shared-python");
        fs::rename(&python, &interpreter)?;
        std::os::unix::fs::symlink(&interpreter, &python)?;
        assert_eq!(
            installed_cli_python_from(Some(tool_dir), None, None, false),
            Some(python.clone())
        );

        fs::set_permissions(&interpreter, fs::Permissions::from_mode(0o600))?;
        assert_eq!(
            installed_cli_python_from(Some(tool_dir), None, None, false),
            None
        );

        fs::set_permissions(&interpreter, fs::Permissions::from_mode(0o700))?;
        fs::remove_file(python.with_file_name("colab"))?;
        assert_eq!(
            installed_cli_python_from(Some(tool_dir), None, None, false),
            None
        );
        Ok(())
    }

    #[test]
    fn embedded_colab_script_fits_within_linux_argv_limit() {
        // Linux enforces MAX_ARG_STRLEN (128 KiB) on each argv element passed to `python -c`.
        assert!(
            COLAB_SCRIPT.len() < 120 * 1024,
            "embedded colab_worker.py is {} bytes; must stay below 120 KiB safety budget",
            COLAB_SCRIPT.len()
        );
    }

    #[test]
    fn parses_accelerator_shorthands_and_formats_labels() {
        let cpu = parse_accelerator_spec("cpu", false).unwrap();
        assert_eq!(cpu.variant, "VARIANT_CPU");
        assert_eq!(cpu.accelerator, "NONE");
        assert_eq!(cpu.shape, "SHAPE_STANDARD");
        assert_eq!(cpu.label(), "Colab · CPU");

        let t4 = parse_accelerator_spec("t4", false).unwrap();
        assert_eq!(t4.variant, "VARIANT_GPU");
        assert_eq!(t4.accelerator, "T4");
        assert_eq!(t4.label(), "Colab · T4");

        let g4 = parse_accelerator_spec("g4", false).unwrap();
        assert_eq!(g4.variant, "VARIANT_GPU");
        assert_eq!(g4.accelerator, "G4");

        let a100_hi = parse_accelerator_spec("A100", true).unwrap();
        assert_eq!(a100_hi.shape, "SHAPE_HIGHMEM");
        assert_eq!(a100_hi.label(), "Colab · A100 High-RAM");

        let tpu = parse_accelerator_spec("tpu", false).unwrap();
        assert_eq!(tpu.variant, "VARIANT_TPU");
        assert_eq!(tpu.accelerator, "v5e1");
        assert_eq!(tpu.label(), "Colab · TPU v5e1");

        assert!(parse_accelerator_spec("quantum-x9", false).is_err());
    }

    #[test]
    fn runtime_normalization_and_backend_serialization() {
        assert_eq!(normalize_runtime_name("abc123"), "runtimes/abc123");
        assert_eq!(
            normalize_runtime_name("/runtimes/abc123"),
            "runtimes/abc123"
        );
        assert_eq!(normalize_runtime_name("runtimes/abc123"), "runtimes/abc123");

        let rt = ColabRuntime {
            name: "runtimes/rt-42".into(),
            runtime_spec: ColabRuntimeSpec::gpu("L4", false),
            version: Some("2026-04".into()),
            connection_info: Some(ColabConnectionInfo {
                url: "https://mock.colab.test".into(),
                expire_time: Some("2026-12-06T00:00:00Z".into()),
                has_token: true,
            }),
        };
        assert_eq!(rt.short_id(), "rt-42");
        let backend = rt.to_backend();
        assert!(backend.is_colab());
        assert_eq!(backend.runtime_name(), Some("runtimes/rt-42"));
        assert_eq!(backend.display_label().as_deref(), Some("Colab · L4"));
        let roundtrip: KernelBackend =
            serde_json::from_value(serde_json::to_value(&backend).unwrap()).unwrap();
        assert_eq!(roundtrip, backend);

        let local = KernelBackend::default();
        assert!(!local.is_colab());
        assert_eq!(local.display_label(), None);
    }

    #[test]
    fn config_dir_from_prefers_override() {
        let dir = config_dir_from(
            Some(OsString::from("/tmp/custom-tb-cfg")),
            Some(PathBuf::from("/Users/alice")),
        )
        .unwrap();
        assert_eq!(dir, PathBuf::from("/tmp/custom-tb-cfg"));

        let fallback = config_dir_from(None, Some(PathBuf::from("/Users/alice"))).unwrap();
        assert_eq!(fallback, PathBuf::from("/Users/alice/.config/turbobook"));
    }

    #[test]
    fn colab_bridge_timeout_kills_process_group_promptly() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let script = dir.path().join("hang-bridge");
        // Spawn a background child in the same process group to confirm PGID termination.
        fs::write(&script, "#!/bin/sh\nsleep 30 &\nwait\n")?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700))?;
        let start = Instant::now();
        let err =
            run_colab_bridge_with_timeout(&script, "get_runtime", b"{}", Duration::from_millis(80))
                .unwrap_err()
                .to_string();
        assert!(err.contains("timed out"), "{err}");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "timed-out bridge took {:?}",
            start.elapsed()
        );
        Ok(())
    }

    #[test]
    fn colab_bridge_timeout_kills_descendant_holding_stdout_after_parent_exits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let script = dir.path().join("orphan-stdout-bridge");
        // Parent exits immediately with status 0 while descendant keeps stdout open.
        fs::write(&script, "#!/bin/sh\nsleep 30 &\nexit 0\n")?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700))?;
        let start = Instant::now();
        let err = run_colab_bridge_with_timeout(
            &script,
            "get_runtime",
            b"{}",
            Duration::from_millis(120),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("timed out"), "{err}");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "descendant holding stdout blocked bridge for {:?}",
            start.elapsed()
        );
        Ok(())
    }

    #[test]
    fn colab_bridge_timeout_handles_large_unread_stdin_and_hanging_discovery() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let ignore_stdin = dir.path().join("ignore-stdin");
        fs::write(&ignore_stdin, "#!/bin/sh\nsleep 30\n")?;
        fs::set_permissions(&ignore_stdin, fs::Permissions::from_mode(0o700))?;
        let big_payload = vec![b'x'; 256 * 1024];
        let start = Instant::now();
        let err = run_colab_bridge_with_timeout(
            &ignore_stdin,
            "upload_file",
            &big_payload,
            Duration::from_millis(120),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("timed out"), "{err}");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "unread stdin blocked bridge for {:?}",
            start.elapsed()
        );

        // Hanging interpreter probe must also stay inside the single total timeout.
        let hanging_py = dir.path().join("hanging-python");
        fs::write(&hanging_py, "#!/bin/sh\nsleep 30\n")?;
        fs::set_permissions(&hanging_py, fs::Permissions::from_mode(0o700))?;
        let start_probe = Instant::now();
        let probe_err = crate::client::resolve_python_with_deadline(
            Some(&hanging_py),
            dir.path(),
            Instant::now() + Duration::from_millis(120),
        )
        .unwrap_err()
        .to_string();
        assert!(probe_err.contains("timed out"), "{probe_err}");
        assert!(
            start_probe.elapsed() < Duration::from_secs(2),
            "hanging python probe blocked for {:?}",
            start_probe.elapsed()
        );
        Ok(())
    }

    #[test]
    fn gpu_and_tpu_accelerator_parsers_enforce_category_and_timeouts_align() {
        assert_eq!(
            parse_gpu_accelerator_spec("t4", false).unwrap().accelerator,
            "T4"
        );
        assert_eq!(
            parse_gpu_accelerator_spec("A100", true).unwrap().shape,
            "SHAPE_HIGHMEM"
        );
        assert!(parse_gpu_accelerator_spec("cpu", false).is_err());
        assert!(parse_gpu_accelerator_spec("none", false).is_err());
        assert!(parse_gpu_accelerator_spec("tpu", false).is_err());
        assert!(parse_gpu_accelerator_spec("v5e1", false).is_err());

        assert_eq!(
            parse_tpu_accelerator_spec("v5e1", false)
                .unwrap()
                .accelerator,
            "v5e1"
        );
        assert_eq!(
            parse_tpu_accelerator_spec("tpu", true).unwrap().shape,
            "SHAPE_HIGHMEM"
        );
        assert!(parse_tpu_accelerator_spec("T4", false).is_err());
        assert!(parse_tpu_accelerator_spec("gpu", false).is_err());
        assert!(parse_tpu_accelerator_spec("cpu", false).is_err());

        // Transfer bridge timeouts must cover Python lookup + 120s transfer (>= 150s).
        assert!(default_timeout_for_action("upload_file") >= Duration::from_secs(150));
        assert!(default_timeout_for_action("download_file") >= Duration::from_secs(150));
    }

    #[test]
    fn validate_runtime_name_blocks_traversal_query_fragment_and_control_chars() -> Result<()> {
        assert_eq!(validate_runtime_name("abc123")?, "runtimes/abc123");
        assert_eq!(validate_runtime_name("runtimes/abc123")?, "runtimes/abc123");
        assert_eq!(
            validate_runtime_name("/runtimes/abc123")?,
            "runtimes/abc123"
        );
        assert_eq!(
            validate_runtime_name("runtimes/rt-42_v1.2~a:b")?,
            "runtimes/rt-42_v1.2~a:b"
        );

        let dir = tempfile::tempdir()?;
        let dummy_file = dir.path().join("payload.bin");
        fs::write(&dummy_file, b"hi")?;
        let out_file = dir.path().join("out.bin");

        for invalid in [
            "",
            " ",
            ".",
            "..",
            "runtimes/",
            "runtimes/.",
            "runtimes/..",
            "../other",
            "runtimes/../other",
            "runtimes/a/b",
            "a/b",
            "//runtimes/abc123",
            "/abc123",
            "runtimes/abc?foo=bar",
            "abc?foo=bar",
            "runtimes/abc#frag",
            "abc#frag",
            "runtimes/abc def",
            "runtimes/abc\n",
            "runtimes/abc\x00",
            "runtimes/abc%2f..",
        ] {
            assert!(
                validate_runtime_name(invalid).is_err(),
                "expected invalid runtime name to fail: {invalid:?}"
            );
            assert!(get_runtime(None, invalid).is_err());
            assert!(delete_runtime(None, invalid).is_err());
            assert!(upload_file(None, invalid, &dummy_file, "remote.bin").is_err());
            assert!(download_file(None, invalid, "remote.bin", &out_file).is_err());
        }
        Ok(())
    }

    #[test]
    fn import_oauth_client_json_enforces_0600_even_over_loose_existing_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("client.json");
        fs::write(
            &src,
            r#"{"installed":{"client_id":"123.apps.googleusercontent.com","client_secret":"top-secret"}}"#,
        )?;
        let cfg = dir.path().join("cfg");
        fs::create_dir_all(&cfg)?;
        let existing = cfg.join("google-oauth.json");
        fs::write(&existing, "{}")?;
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o644))?;

        let dest = import_oauth_client_json_to(&src, &cfg)?;
        assert_eq!(dest, existing);
        let mode = fs::symlink_metadata(&dest)?.mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(fs::read_to_string(&dest)?.contains("top-secret"));
        Ok(())
    }

    #[test]
    fn runtime_probe_classifier_requires_exact_structured_not_found_confirmation() {
        // Explicit structured confirmation with matching runtime_name -> ConfirmedNotFound.
        assert_eq!(
            parse_runtime_probe(
                "runtimes/rt-1",
                Ok(json!({
                    "found": false,
                    "runtime_not_found": true,
                    "runtime_name": "runtimes/rt-1",
                    "error": "HTTP 404 Not Found"
                })),
            ),
            RuntimeProbe::ConfirmedNotFound
        );

        // Mismatched runtime_name MUST return AmbiguousError, NOT ConfirmedNotFound.
        assert!(matches!(
            parse_runtime_probe(
                "runtimes/rt-1",
                Ok(json!({
                    "found": false,
                    "runtime_not_found": true,
                    "runtime_name": "runtimes/rt-other",
                    "error": "HTTP 404 Not Found"
                })),
            ),
            RuntimeProbe::AmbiguousError(_)
        ));

        // HTTP 503 with UPSTREAM_NOT_FOUND (structured or error string) MUST be AmbiguousError.
        assert!(matches!(
            parse_runtime_probe(
                "runtimes/rt-1",
                Ok(json!({
                    "found": false,
                    "runtime_not_found": false,
                    "runtime_name": "runtimes/rt-1",
                    "error": "HTTP 503 UPSTREAM_NOT_FOUND"
                })),
            ),
            RuntimeProbe::AmbiguousError(_)
        ));
        assert!(matches!(
            parse_runtime_probe(
                "runtimes/rt-1",
                Err(anyhow::anyhow!(
                    "HTTP 503 Service Unavailable: UPSTREAM_NOT_FOUND"
                )),
            ),
            RuntimeProbe::AmbiguousError(_)
        ));

        // Auth failure or account/assignment 404 errors MUST be AmbiguousError.
        assert!(matches!(
            parse_runtime_probe(
                "runtimes/rt-1",
                Err(anyhow::anyhow!(
                    "HTTP 404 Not Found: account assignment missing"
                )),
            ),
            RuntimeProbe::AmbiguousError(_)
        ));
        assert!(matches!(
            parse_runtime_probe(
                "runtimes/rt-1",
                Err(anyhow::anyhow!("OAuth token expired (401 Unauthorized)")),
            ),
            RuntimeProbe::AmbiguousError(_)
        ));

        // Valid runtime payload -> Found.
        assert!(matches!(
            parse_runtime_probe(
                "runtimes/rt-1",
                Ok(json!({
                    "found": true,
                    "runtime_name": "runtimes/rt-1",
                    "runtime": { "name": "runtimes/rt-1" }
                })),
            ),
            RuntimeProbe::Found(rt) if rt.name == "runtimes/rt-1"
        ));
    }

    #[test]
    fn colab_bridge_timeout_returns_promptly_when_setsid_descendant_holds_stdout_open() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let pid_file = dir.path().join("detached.pid");
        let python = crate::client::resolve_python(None, dir.path())?;
        let wrapper = dir.path().join("setsid-holder");
        // Spawn a detached `os.setsid()` descendant that survives process-group SIGKILL
        // while keeping stdout and stderr pipes open for 30s.
        let script = format!(
            "#!/bin/sh\nexec \"{}\" -c \"\nimport os, subprocess, sys, time\n\
             p = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)'], \
             start_new_session=True, stdin=subprocess.DEVNULL, stdout=sys.stdout, stderr=sys.stderr)\n\
             open(r'{}', 'w').write(str(p.pid))\n\
             time.sleep(30)\n\"\n",
            python.display(),
            pid_file.display()
        );
        fs::write(&wrapper, script)?;
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;

        let start = Instant::now();
        let err = run_colab_bridge_with_timeout(
            &wrapper,
            "get_runtime",
            b"{}",
            Duration::from_millis(180),
        )
        .unwrap_err()
        .to_string();
        let elapsed = start.elapsed();

        // Clean up the detached sleep descendant so the test leaves no orphan process behind.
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
            "detached setsid() descendant holding stdout blocked timeout return for {elapsed:?}"
        );
        Ok(())
    }

    #[test]
    fn colab_bridge_propagates_tb_deadline_epoch_ms_env_var() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let script = dir.path().join("echo-deadline");
        fs::write(
            &script,
            "#!/bin/sh\n\
             cat >/dev/null\n\
             printf '{\"ok\":true,\"data\":{\"deadline_ms\":\"%s\"}}\\n' \"$TB_DEADLINE_EPOCH_MS\"\n",
        )?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700))?;

        let before_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let data =
            run_colab_bridge_with_timeout(&script, "get_runtime", b"{}", Duration::from_secs(10))?;
        let propagated: u64 = data["deadline_ms"]
            .as_str()
            .expect("TB_DEADLINE_EPOCH_MS must be set")
            .parse()?;
        assert!(
            propagated >= before_ms + 5_000 && propagated <= before_ms + 20_000,
            "unexpected TB_DEADLINE_EPOCH_MS={propagated} vs before_ms={before_ms}"
        );
        Ok(())
    }

    #[test]
    fn delete_runtime_receipt_requires_explicit_matching_deleted_id() {
        // Matching normalized IDs succeed.
        assert_eq!(
            decode_delete_runtime_receipt("rt-123", &json!({ "deleted": "runtimes/rt-123" }))
                .unwrap(),
            "runtimes/rt-123"
        );
        assert_eq!(
            decode_delete_runtime_receipt("runtimes/rt-123", &json!({ "deleted": "rt-123" }))
                .unwrap(),
            "runtimes/rt-123"
        );

        // Missing, null, empty, non-string, or invalid `deleted` fields MUST fail (never default).
        for payload in [
            json!({}),
            json!({ "deleted": null }),
            json!({ "deleted": "" }),
            json!({ "deleted": "   " }),
            json!({ "deleted": true }),
            json!({ "deleted": 123 }),
            json!({ "deleted": "../bad" }),
        ] {
            let err = decode_delete_runtime_receipt("runtimes/rt-123", &payload).unwrap_err();
            assert!(
                format!("{err:#}").contains("deleted") || format!("{err:#}").contains("runtime"),
                "payload {payload}: {err:#}"
            );
        }

        // Mismatched `deleted` runtime ID MUST fail.
        let mismatch = decode_delete_runtime_receipt(
            "runtimes/rt-123",
            &json!({ "deleted": "runtimes/rt-999" }),
        )
        .unwrap_err();
        assert!(format!("{mismatch:#}").contains("mismatch"), "{mismatch:#}");
    }

    #[test]
    fn parse_allocated_runtime_malformed_details_preserves_owned_allocation_state() {
        // Malformed `version` (integer instead of string) with `created: false`.
        let err_unconfirmed = parse_allocated_runtime(
            &json!({
                "runtime": {
                    "name": "runtimes/malformed-unconfirmed",
                    "version": 1
                },
                "created": false
            }),
            None,
            None,
        )
        .err()
        .expect("malformed runtime details must fail");
        assert!(
            format!("{:#}", err_unconfirmed.error).contains("invalid runtime details"),
            "{:#}",
            err_unconfirmed.error
        );
        let mut owned_unconfirmed = err_unconfirmed
            .allocation
            .expect("must preserve OwnedColabAllocation for malformed details");
        assert_eq!(
            owned_unconfirmed.runtime_name(),
            Some("runtimes/malformed-unconfirmed")
        );
        assert!(!owned_unconfirmed.is_created());
        owned_unconfirmed.disarm();

        // Malformed `runtimeSpec.variant` (integer instead of string) with `created: true`.
        let err_created = parse_allocated_runtime(
            &json!({
                "runtime": {
                    "name": "runtimes/malformed-created",
                    "runtimeSpec": {
                        "variant": 42
                    }
                },
                "created": true
            }),
            None,
            None,
        )
        .err()
        .expect("malformed runtime details must fail");
        let mut owned_created = err_created
            .allocation
            .expect("must preserve OwnedColabAllocation for malformed created runtime");
        assert_eq!(
            owned_created.runtime_name(),
            Some("runtimes/malformed-created")
        );
        assert!(owned_created.is_created());
        owned_created.disarm();
    }
}
