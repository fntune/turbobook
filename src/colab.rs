//! Google Colab runtime lifecycle, hybrid credential discovery, and file transfer bridge.
//!
//! The embedded Python helper (`colab_worker.py`) handles HTTPS, OAuth, and Jupyter proxy I/O.
//! It can use the installed Google Colab CLI for personal Colab sessions.

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    env,
    ffi::OsString,
    fs,
    io::{Read, Write},
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const COLAB_FAST_API_TIMEOUT: Duration = Duration::from_secs(45);
const COLAB_DEFAULT_API_TIMEOUT: Duration = Duration::from_secs(120);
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

    let dir = config_dir()?;
    fs::create_dir_all(&dir)?;
    let dest = dir.join("google-oauth.json");
    crate::storage::write_atomic(&dest, raw.as_bytes())?;
    let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o600));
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

fn resolve_bridge_python(python: Option<&Path>) -> Result<PathBuf> {
    if let Some(installed) = installed_cli_python() {
        return Ok(installed);
    }
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    if let Ok(resolved) = crate::client::resolve_python(python, &cwd) {
        return Ok(resolved);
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
        _ => COLAB_DEFAULT_API_TIMEOUT,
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
    let py = resolve_bridge_python(python)?;
    let payload = serde_json::to_vec(&json!({
        "action": action,
        "params": params,
    }))?;
    run_colab_bridge_with_timeout(&py, action, &payload, timeout)
}

fn terminate_process_group(child: &mut std::process::Child) {
    if let Ok(pgid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: child was spawned in its own process group (`process_group(0)`).
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn run_colab_bridge_with_timeout(
    py: &Path,
    action: &str,
    payload: &[u8],
    timeout: Duration,
) -> Result<Value> {
    let mut child = Command::new(py)
        .args(["-I", "-u", "-c", COLAB_SCRIPT, "--api"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .with_context(|| format!("launch Colab bridge with {}", py.display()))?;

    let mut stdout_pipe = child
        .stdout
        .take()
        .context("Colab bridge stdout was not piped")?;
    let mut stderr_pipe = child
        .stderr
        .take()
        .context("Colab bridge stderr was not piped")?;

    let stdout_handle = thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        stdout_pipe.read_to_end(&mut buf)?;
        Ok(buf)
    });
    let stderr_handle = thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        stderr_pipe.read_to_end(&mut buf)?;
        Ok(buf)
    });

    if let Some(mut stdin) = child.stdin.take()
        && let Err(error) = stdin.write_all(payload)
    {
        drop(stdin);
        terminate_process_group(&mut child);
        let _ = stdout_handle.join();
        let _ = stderr_handle.join();
        return Err(error).with_context(|| format!("write Colab bridge request for '{action}'"));
    }

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None => {
                if Instant::now() >= deadline {
                    terminate_process_group(&mut child);
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    bail!("Colab API action '{action}' timed out after {timeout:?}");
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    };

    let stdout_bytes = stdout_handle
        .join()
        .map_err(|_| anyhow!("Colab bridge stdout reader panicked"))??;
    let stderr_bytes = stderr_handle
        .join()
        .map_err(|_| anyhow!("Colab bridge stderr reader panicked"))??;

    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let stderr = String::from_utf8_lossy(&stderr_bytes);
    let line = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .with_context(|| {
            let err = stderr.trim();
            if err.is_empty() {
                format!("Colab bridge exited with status {status}")
            } else {
                format!("Colab bridge failed: {err}")
            }
        })?;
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

pub(crate) struct RuntimeAllocation {
    name: String,
    created: bool,
}

impl RuntimeAllocation {
    pub(crate) fn startup_failed(
        &self,
        python: Option<&Path>,
        error: anyhow::Error,
    ) -> anyhow::Error {
        let name = &self.name;
        let stop_command = format!("turbobook colab stop {name}");
        if !self.created {
            return error.context(format!(
                "Colab returned runtime {name} without confirmation of a new allocation. \
                 To stop it after you verify ownership, run `{stop_command}`."
            ));
        }
        match delete_runtime(python, name) {
            Ok(_) => error.context(format!("Stopped newly allocated Colab runtime {name}.")),
            Err(cleanup) => error.context(format!(
                "Colab runtime {name} can still be active because cleanup failed ({cleanup:#}). \
                 To stop it, run `{stop_command}`."
            )),
        }
    }
}

pub(crate) fn allocate_runtime(
    python: Option<&Path>,
    spec: &ColabRuntimeSpec,
    current_runtime: Option<&str>,
) -> Result<(ColabRuntime, RuntimeAllocation)> {
    let data = call_colab_api(
        python,
        "create_runtime",
        json!({
            "variant": spec.variant,
            "accelerator": spec.accelerator,
            "shape": spec.shape,
        }),
    )
    .context("Colab allocation failed. To check for an active runtime, run `turbobook colab runtimes`. To stop a runtime you own, run `turbobook colab stop RUNTIME_ID`.")?;
    let runtime = data.get("runtime").unwrap_or(&Value::Null);
    let name = runtime
        .get("name")
        .and_then(Value::as_str)
        .and_then(allocation_name)
        .context("Colab returned no usable runtime ID. Run `turbobook colab runtimes` to find it. To stop a runtime you own, run `turbobook colab stop RUNTIME_ID`.")?;
    let created = data.get("created").and_then(Value::as_bool) == Some(true)
        && current_runtime != Some(name.as_str());
    let allocation = RuntimeAllocation { name, created };
    let runtime = serde_json::from_value(runtime.clone())
        .context("Colab returned invalid runtime details")
        .map_err(|error| allocation.startup_failed(python, error))?;
    Ok((runtime, allocation))
}

fn allocation_name(name: &str) -> Option<String> {
    let name = normalize_runtime_name(name);
    let id = name.strip_prefix("runtimes/")?;
    (!matches!(id, "" | "." | "..")
        && id.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b':')
        }))
    .then_some(name)
}

pub fn get_runtime(python: Option<&Path>, runtime_name: &str) -> Result<ColabRuntime> {
    let data = call_colab_api(
        python,
        "get_runtime",
        json!({
            "runtime_name": normalize_runtime_name(runtime_name),
        }),
    )?;
    let rt = data
        .get("runtime")
        .cloned()
        .context("get_runtime response missing runtime")?;
    Ok(serde_json::from_value(rt)?)
}

/// Returns true when a Colab API error confirms the target runtime no longer exists.
pub fn is_runtime_not_found(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}").to_ascii_lowercase();
    text.contains("no longer in the signed-in colab account")
        || text.contains("http 404")
        || text.contains("404 not found")
        || text.contains("runtime not found")
        || text.contains("not_found")
}

pub fn delete_runtime(python: Option<&Path>, runtime_name: &str) -> Result<String> {
    let normalized = normalize_runtime_name(runtime_name);
    let data = call_colab_api(
        python,
        "delete_runtime",
        json!({
            "runtime_name": normalized,
        }),
    )?;
    Ok(data
        .get("deleted")
        .and_then(Value::as_str)
        .unwrap_or(&normalized)
        .to_owned())
}

pub fn upload_file(
    python: Option<&Path>,
    runtime_name: &str,
    local_path: &Path,
    remote_path: &str,
) -> Result<ColabTransferReport> {
    let abs_local = crate::storage::absolute(local_path)?;
    ensure!(
        abs_local.is_file(),
        "local file not found: {}",
        abs_local.display()
    );
    let data = call_colab_api(
        python,
        "upload_file",
        json!({
            "runtime_name": normalize_runtime_name(runtime_name),
            "local_path": abs_local.to_string_lossy(),
            "remote_path": remote_path,
        }),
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
    let abs_local = crate::storage::absolute(local_path)?;
    let data = call_colab_api(
        python,
        "download_file",
        json!({
            "runtime_name": normalize_runtime_name(runtime_name),
            "remote_path": remote_path,
            "local_path": abs_local.to_string_lossy(),
        }),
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
}
