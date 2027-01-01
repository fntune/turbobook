//! SQL connection registry (`connections.toml`) and disk-backed schema cache.
//!
//! Includes a self-contained, zero-dependency TOML subset parser and round-trip
//! serializer, safe credential resolution (`password_env` / `password_cmd`),
//! secret-redacting `Debug`/`Display` implementations, and compact AI prompt
//! schema formatting.

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    env, fmt, fs,
    io::ErrorKind,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    str::FromStr,
    time::{Duration, Instant},
};

pub(crate) const DEFAULT_PASSWORD_CMD_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CMD_STDERR_BYTES: usize = 512;

/// Supported SQL connection backends.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionKind {
    Duckdb,
    Sqlite,
    Postgres,
    Mysql,
    Snowflake,
    Bigquery,
    Clickhouse,
}

impl ConnectionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Duckdb => "duckdb",
            Self::Sqlite => "sqlite",
            Self::Postgres => "postgres",
            Self::Mysql => "mysql",
            Self::Snowflake => "snowflake",
            Self::Bigquery => "bigquery",
            Self::Clickhouse => "clickhouse",
        }
    }
}

impl fmt::Display for ConnectionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ConnectionKind {
    type Err = anyhow::Error;

    fn from_str(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "duckdb" => Ok(Self::Duckdb),
            "sqlite" | "sqlite3" => Ok(Self::Sqlite),
            "postgres" | "postgresql" => Ok(Self::Postgres),
            "mysql" => Ok(Self::Mysql),
            "snowflake" => Ok(Self::Snowflake),
            "bigquery" => Ok(Self::Bigquery),
            "clickhouse" => Ok(Self::Clickhouse),
            other => bail!("unsupported SQL connection kind '{other}'"),
        }
    }
}

/// Configuration for a single named SQL connection from `connections.toml`.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct ConnectionConfig {
    pub name: String,
    #[serde(rename = "type", alias = "kind")]
    pub kind: ConnectionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_cmd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssl_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warehouse: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authenticator: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, String>,
}

impl fmt::Debug for ConnectionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_path = self.path.as_deref().map(redact_url_credentials);
        let redacted_extra: BTreeMap<&str, String> = self
            .extra
            .iter()
            .map(|(k, v)| {
                let shown = if is_sensitive_key(k) {
                    "[REDACTED]".to_owned()
                } else {
                    redact_url_credentials(v)
                };
                (k.as_str(), shown)
            })
            .collect();

        f.debug_struct("ConnectionConfig")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("path", &redacted_path)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("database", &self.database)
            .field("user", &self.user)
            .field(
                "password_env",
                &self.password_env.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "password_cmd",
                &self.password_cmd.as_ref().map(|_| "[REDACTED]"),
            )
            .field("ssl_mode", &self.ssl_mode)
            .field("account", &self.account)
            .field("warehouse", &self.warehouse)
            .field("authenticator", &self.authenticator)
            .field("extra", &redacted_extra)
            .finish()
    }
}

impl fmt::Display for ConnectionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(path) = &self.path {
            return write!(
                f,
                "{} ({} @ {})",
                self.name,
                self.kind,
                redact_url_credentials(path)
            );
        }
        if let Some(host) = &self.host {
            write!(
                f,
                "{} ({} @ {}",
                self.name,
                self.kind,
                redact_url_credentials(host)
            )?;
            if let Some(port) = self.port {
                write!(f, ":{port}")?;
            }
            if let Some(db) = &self.database {
                write!(f, "/{db}")?;
            }
            return f.write_str(")");
        }
        if let Some(account) = &self.account {
            write!(f, "{} ({} @ {}", self.name, self.kind, account)?;
            if let Some(db) = &self.database {
                write!(f, "/{db}")?;
            }
            return f.write_str(")");
        }
        write!(f, "{} ({})", self.name, self.kind)
    }
}

impl ConnectionConfig {
    /// Redacted human-readable connection target summary (never includes secrets).
    pub fn redacted_detail(&self) -> String {
        if let Some(path) = &self.path {
            return redact_url_credentials(path);
        }
        if let Some(host) = &self.host {
            let mut out = redact_url_credentials(host);
            if let Some(port) = self.port {
                out.push_str(&format!(":{port}"));
            }
            if let Some(db) = &self.database {
                out.push('/');
                out.push_str(db);
            }
            return out;
        }
        if let Some(account) = &self.account {
            let mut out = account.clone();
            if let Some(db) = &self.database {
                out.push('/');
                out.push_str(db);
            }
            return out;
        }
        self.database.clone().unwrap_or_default()
    }

    /// Resolve runtime credentials (`password_env` / `password_cmd`) into a JSON
    /// payload suitable for the Python worker's `execute_sql` and
    /// `introspect_schema` commands.
    pub(crate) fn worker_spec(&self, colab: bool) -> Result<Value> {
        self.resolve_for_worker_with_timeout(colab, DEFAULT_PASSWORD_CMD_TIMEOUT)
    }

    /// Resolve runtime credentials into a worker payload, bounding any `password_cmd`
    /// execution to `cmd_timeout`.
    pub(crate) fn resolve_for_worker_with_timeout(
        &self,
        colab: bool,
        cmd_timeout: Duration,
    ) -> Result<Value> {
        if cmd_timeout.is_zero() && !colab && self.password_cmd.is_some() {
            return Err(std::io::Error::new(
                ErrorKind::TimedOut,
                format!(
                    "password_cmd for connection '{}' timed out after {cmd_timeout:?}",
                    self.name
                ),
            )
            .into());
        }
        self.resolve_for_worker_with_deadline(colab, Instant::now() + cmd_timeout)
    }

    /// Resolve runtime credentials into a worker payload, bounding any `password_cmd`
    /// execution and stdout/stderr pipe draining to a single absolute `deadline`.
    pub(crate) fn resolve_for_worker_with_deadline(
        &self,
        colab: bool,
        deadline: Instant,
    ) -> Result<Value> {
        if !colab {
            return self.resolve_runtime_spec_with_deadline(deadline);
        }
        ensure!(
            matches!(self.kind, ConnectionKind::Duckdb | ConnectionKind::Sqlite),
            "Colab supports only DuckDB and SQLite. Choose a supported connection before running SQL."
        );
        let mut spec = serde_json::json!({"type":self.kind.as_str(),"name":self.name});
        if let Some(path) = &self.path {
            spec["path"] = Value::String(path.clone());
        }
        Ok(spec)
    }

    pub fn resolve_runtime_spec(&self) -> Result<Value> {
        self.resolve_runtime_spec_with_timeout(DEFAULT_PASSWORD_CMD_TIMEOUT)
    }

    /// Resolve runtime credentials with an explicit timeout for `password_cmd`.
    pub fn resolve_runtime_spec_with_timeout(&self, cmd_timeout: Duration) -> Result<Value> {
        if cmd_timeout.is_zero() && self.password_cmd.is_some() {
            return Err(std::io::Error::new(
                ErrorKind::TimedOut,
                format!(
                    "password_cmd for connection '{}' timed out after {cmd_timeout:?}",
                    self.name
                ),
            )
            .into());
        }
        self.resolve_runtime_spec_with_deadline(Instant::now() + cmd_timeout)
    }

    /// Resolve runtime credentials with a single absolute deadline for `password_cmd`.
    pub fn resolve_runtime_spec_with_deadline(&self, deadline: Instant) -> Result<Value> {
        self.resolve_runtime_spec_with_env(deadline, |var| env::var(var))
    }

    fn resolve_runtime_spec_with_env<F>(&self, deadline: Instant, lookup_env: F) -> Result<Value>
    where
        F: FnOnce(&str) -> std::result::Result<String, env::VarError>,
    {
        ensure!(
            !(self.password_env.is_some() && self.password_cmd.is_some()),
            "connection '{}' cannot specify both password_env and password_cmd",
            self.name
        );

        let mut map = Map::new();
        map.insert("name".into(), Value::String(self.name.clone()));
        map.insert("type".into(), Value::String(self.kind.as_str().to_owned()));

        if let Some(path) = &self.path {
            map.insert("path".into(), Value::String(expand_tilde(path)));
        }
        if let Some(host) = &self.host {
            map.insert("host".into(), Value::String(host.clone()));
        }
        if let Some(port) = self.port {
            map.insert("port".into(), Value::from(port));
        }
        if let Some(database) = &self.database {
            map.insert("database".into(), Value::String(database.clone()));
        }
        if let Some(user) = &self.user {
            map.insert("user".into(), Value::String(user.clone()));
        }
        if let Some(ssl_mode) = &self.ssl_mode {
            map.insert("ssl_mode".into(), Value::String(ssl_mode.clone()));
        }
        if let Some(account) = &self.account {
            map.insert("account".into(), Value::String(account.clone()));
        }
        if let Some(warehouse) = &self.warehouse {
            map.insert("warehouse".into(), Value::String(warehouse.clone()));
        }
        if let Some(authenticator) = &self.authenticator {
            map.insert("authenticator".into(), Value::String(authenticator.clone()));
        }

        if let Some(env_var) = &self.password_env {
            let secret = lookup_env(env_var).map_err(|err| {
                anyhow!(
                    "failed to resolve password_env '{}' for connection '{}': {err}",
                    env_var,
                    self.name
                )
            })?;
            map.insert("password".into(), Value::String(secret));
        } else if let Some(cmd) = &self.password_cmd {
            let secret = run_password_cmd_with_deadline(&self.name, cmd, deadline)?;
            map.insert("password".into(), Value::String(secret));
        }

        if !self.extra.is_empty() {
            let extra_map: Map<String, Value> = self
                .extra
                .iter()
                .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                .collect();
            map.insert("extra".into(), Value::Object(extra_map));
        }

        Ok(Value::Object(map))
    }
}

/// Produce a log-safe copy of a resolved runtime spec with secrets redacted.
pub fn redact_runtime_spec(spec: &Value) -> Value {
    match spec {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if is_sensitive_key(k) {
                    out.insert(k.clone(), Value::String("[REDACTED]".into()));
                } else {
                    out.insert(k.clone(), redact_runtime_spec(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_runtime_spec).collect()),
        Value::String(s) => Value::String(redact_url_credentials(s)),
        other => other.clone(),
    }
}

fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    if lower == "authenticator" {
        return false;
    }
    lower.contains("pass")
        || lower.contains("pwd")
        || lower.contains("secret")
        || lower.contains("token")
        || lower.contains("key")
        || lower.contains("cred")
        || lower.contains("auth")
}

fn redact_url_credentials(raw: &str) -> String {
    let Some(scheme_end) = raw.find("://") else {
        return raw.to_owned();
    };
    let after_scheme = &raw[scheme_end + 3..];
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    let Some(at_pos) = authority.rfind('@') else {
        return raw.to_owned();
    };
    let userinfo = &authority[..at_pos];
    let Some(colon_pos) = userinfo.find(':') else {
        return raw.to_owned();
    };
    let mut out = String::with_capacity(raw.len());
    out.push_str(&raw[..scheme_end + 3]);
    out.push_str(&userinfo[..colon_pos]);
    out.push_str(":[REDACTED]");
    out.push_str(&after_scheme[at_pos..]);
    out
}

fn expand_tilde(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = env::home_dir()
    {
        return home.join(rest).to_string_lossy().into_owned();
    }
    path.to_owned()
}

fn run_password_cmd_with_deadline(conn_name: &str, cmd: &str, deadline: Instant) -> Result<String> {
    if Instant::now() >= deadline {
        return Err(std::io::Error::new(
            ErrorKind::TimedOut,
            format!("password_cmd for connection '{conn_name}' timed out before execution"),
        )
        .into());
    }
    let mut child = Command::new("sh")
        .args(["-c", cmd])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .with_context(|| format!("spawn password_cmd for connection '{conn_name}'"))?;

    let pgid = libc::pid_t::try_from(child.id()).ok().filter(|&p| p > 0);
    let output = match crate::process::run_child_with_deadline(&mut child, pgid, None, deadline) {
        Ok(output) => output,
        Err(crate::process::ChildWaitError::TimedOut) => {
            return Err(std::io::Error::new(
                ErrorKind::TimedOut,
                format!("password_cmd for connection '{conn_name}' timed out"),
            )
            .into());
        }
        Err(crate::process::ChildWaitError::Io(err)) => return Err(err),
    };

    if !output.status.success() {
        let stderr_preview = String::from_utf8_lossy(
            &output.stderr[..output.stderr.len().min(MAX_CMD_STDERR_BYTES)],
        );
        let stderr_trimmed = stderr_preview.trim();
        let code = output
            .status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".into());
        if stderr_trimmed.is_empty() {
            bail!("password_cmd for connection '{conn_name}' exited with status {code}");
        }
        bail!(
            "password_cmd for connection '{conn_name}' exited with status {code}: {stderr_trimmed}"
        );
    }

    let stdout = String::from_utf8(output.stdout).map_err(|_| {
        anyhow!("password_cmd for connection '{conn_name}' returned non-UTF-8 data")
    })?;
    Ok(stdout.trim().to_owned())
}

/// Built-in implicit in-memory DuckDB connection (`local`).
pub fn default_local_connection() -> ConnectionConfig {
    ConnectionConfig {
        name: "local".into(),
        kind: ConnectionKind::Duckdb,
        path: Some(":memory:".into()),
        host: None,
        port: None,
        database: None,
        user: None,
        password_env: None,
        password_cmd: None,
        ssl_mode: None,
        account: None,
        warehouse: None,
        authenticator: None,
        extra: BTreeMap::new(),
    }
}

/// Resolve the default path to `connections.toml` (`TURBOBOOK_CONNECTIONS_FILE`
/// if set, otherwise `~/.config/turbobook/connections.toml`).
pub fn default_connections_path() -> Result<PathBuf> {
    default_connections_path_from(env::var_os("TURBOBOOK_CONNECTIONS_FILE"))
}

fn default_connections_path_from(override_path: Option<std::ffi::OsString>) -> Result<PathBuf> {
    if let Some(override_path) = override_path
        && !override_path.is_empty()
    {
        return Ok(PathBuf::from(override_path));
    }
    Ok(env::home_dir()
        .context("cannot find home directory")?
        .join(".config")
        .join("turbobook")
        .join("connections.toml"))
}

/// Load configured SQL connections from `path` (or [`default_connections_path`]).
///
/// Returns an empty `Vec` if the config file does not exist (callers may fall
/// back to [`default_local_connection`]).
pub fn load_connections(path: Option<&Path>) -> Result<Vec<ConnectionConfig>> {
    let resolved = match path {
        Some(p) => p.to_path_buf(),
        None => default_connections_path()?,
    };
    let text = match fs::read_to_string(&resolved) {
        Ok(content) => content,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(err).with_context(|| format!("read connections {}", resolved.display()));
        }
    };
    parse_connections(&text).with_context(|| format!("parse connections {}", resolved.display()))
}

/// Return all effective connections from `path` (or [`default_connections_path`]),
/// including the implicit in-memory `local` DuckDB connection when not overridden.
pub fn list_effective_connections_from(path: Option<&Path>) -> Result<Vec<ConnectionConfig>> {
    let configured = load_connections(path)?;
    let has_local = configured.iter().any(|conn| conn.name == "local");
    let mut all = Vec::with_capacity(configured.len() + usize::from(!has_local));
    if !has_local {
        all.push(default_local_connection());
    }
    all.extend(configured);
    Ok(all)
}

/// Return all effective connections, including the implicit in-memory `local`
/// DuckDB connection when not overridden in `connections.toml`.
pub fn list_effective_connections() -> Result<Vec<ConnectionConfig>> {
    list_effective_connections_from(None)
}

/// Look up a SQL connection by name from `path` (or [`default_connections_path`]),
/// falling back to the implicit in-memory `local` DuckDB connection when omitted or `"local"`.
pub fn resolve_connection_config_from(
    path: Option<&Path>,
    name: Option<&str>,
) -> Result<ConnectionConfig> {
    let target = name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("local");
    let configured = load_connections(path)?;
    if let Some(found) = configured.into_iter().find(|conn| conn.name == target) {
        return Ok(found);
    }
    if target == "local" {
        return Ok(default_local_connection());
    }
    bail!("unknown SQL connection '{target}' (configure it in connections.toml or use 'local')")
}

/// Look up a SQL connection by name from `connections.toml`, falling back to
/// the implicit in-memory `local` DuckDB connection when omitted or `"local"`.
pub fn resolve_connection_config(name: Option<&str>) -> Result<ConnectionConfig> {
    resolve_connection_config_from(None, name)
}

/// Atomically persist `connections` as TOML to `path` (or [`default_connections_path`]).
pub fn save_connections(path: Option<&Path>, connections: &[ConnectionConfig]) -> Result<PathBuf> {
    let resolved = match path {
        Some(p) => p.to_path_buf(),
        None => default_connections_path()?,
    };
    if let Some(parent) = resolved.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create directory {}", parent.display()))?;
    }
    let content = serialize_connections(connections);
    crate::storage::write_atomic_private(&resolved, content.as_bytes())?;
    Ok(resolved)
}

/// Parse a `connections.toml` string into [`ConnectionConfig`] entries.
pub fn parse_connections(input: &str) -> Result<Vec<ConnectionConfig>> {
    let sections = parse_toml_sections(input)?;
    let mut seen_names = HashSet::new();
    let mut configs = Vec::with_capacity(sections.len());

    for (raw_section, table) in sections {
        let name = normalize_connection_section(&raw_section)?;
        ensure!(
            seen_names.insert(name.clone()),
            "duplicate connection '{name}'"
        );

        let kind_val = match (table.get("type"), table.get("kind")) {
            (Some(t), Some(k)) => {
                let ts = expect_string(&name, "type", t)?;
                let ks = expect_string(&name, "kind", k)?;
                ensure!(
                    ts.eq_ignore_ascii_case(&ks),
                    "connection '{name}' specifies conflicting type '{ts}' and kind '{ks}'"
                );
                ts
            }
            (Some(v), None) => expect_string(&name, "type", v)?,
            (None, Some(v)) => expect_string(&name, "kind", v)?,
            (None, None) => bail!("connection '{name}' is missing required 'type' field"),
        };
        let kind = ConnectionKind::from_str(&kind_val)?;

        let mut cfg = ConnectionConfig {
            name: name.clone(),
            kind,
            path: None,
            host: None,
            port: None,
            database: None,
            user: None,
            password_env: None,
            password_cmd: None,
            ssl_mode: None,
            account: None,
            warehouse: None,
            authenticator: None,
            extra: BTreeMap::new(),
        };

        for (key, value) in table {
            match key.as_str() {
                "type" | "kind" => {}
                "path" => cfg.path = Some(expect_string(&name, &key, &value)?),
                "host" => cfg.host = Some(expect_string(&name, &key, &value)?),
                "port" => {
                    let port_i64 = match value {
                        TomlValue::Int(n) => n,
                        other => bail!(
                            "connection '{name}' field 'port' must be an integer, got {other:?}"
                        ),
                    };
                    let port =
                        u16::try_from(port_i64)
                            .ok()
                            .filter(|&p| p > 0)
                            .ok_or_else(|| {
                                anyhow!("connection '{name}' has out-of-range port {port_i64}")
                            })?;
                    cfg.port = Some(port);
                }
                "database" => cfg.database = Some(expect_string(&name, &key, &value)?),
                "user" => cfg.user = Some(expect_string(&name, &key, &value)?),
                "password_env" => cfg.password_env = Some(expect_string(&name, &key, &value)?),
                "password_cmd" => cfg.password_cmd = Some(expect_string(&name, &key, &value)?),
                "ssl_mode" => cfg.ssl_mode = Some(expect_string(&name, &key, &value)?),
                "account" => cfg.account = Some(expect_string(&name, &key, &value)?),
                "warehouse" => cfg.warehouse = Some(expect_string(&name, &key, &value)?),
                "authenticator" => cfg.authenticator = Some(expect_string(&name, &key, &value)?),
                _ => {
                    cfg.extra.insert(key, value.into_string());
                }
            }
        }

        configs.push(cfg);
    }

    Ok(configs)
}

/// Serialize [`ConnectionConfig`] entries into canonical round-trip TOML.
pub fn serialize_connections(connections: &[ConnectionConfig]) -> String {
    let mut out = String::new();
    for (idx, conn) in connections.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push('[');
        out.push_str(&format_toml_key(&conn.name));
        out.push_str("]\n");

        push_toml_str(&mut out, "type", conn.kind.as_str());
        if let Some(path) = &conn.path {
            push_toml_str(&mut out, "path", path);
        }
        if let Some(host) = &conn.host {
            push_toml_str(&mut out, "host", host);
        }
        if let Some(port) = conn.port {
            out.push_str(&format!("port = {port}\n"));
        }
        if let Some(database) = &conn.database {
            push_toml_str(&mut out, "database", database);
        }
        if let Some(user) = &conn.user {
            push_toml_str(&mut out, "user", user);
        }
        if let Some(password_env) = &conn.password_env {
            push_toml_str(&mut out, "password_env", password_env);
        }
        if let Some(password_cmd) = &conn.password_cmd {
            push_toml_str(&mut out, "password_cmd", password_cmd);
        }
        if let Some(ssl_mode) = &conn.ssl_mode {
            push_toml_str(&mut out, "ssl_mode", ssl_mode);
        }
        if let Some(account) = &conn.account {
            push_toml_str(&mut out, "account", account);
        }
        if let Some(warehouse) = &conn.warehouse {
            push_toml_str(&mut out, "warehouse", warehouse);
        }
        if let Some(authenticator) = &conn.authenticator {
            push_toml_str(&mut out, "authenticator", authenticator);
        }
        for (k, v) in &conn.extra {
            push_toml_str(&mut out, k, v);
        }
    }
    out
}

fn expect_string(conn_name: &str, field: &str, value: &TomlValue) -> Result<String> {
    match value {
        TomlValue::Str(s) => Ok(s.clone()),
        other => bail!("connection '{conn_name}' field '{field}' must be a string, got {other:?}"),
    }
}

fn normalize_connection_section(segments: &[String]) -> Result<String> {
    match segments {
        [name] if !name.is_empty() => Ok(name.clone()),
        [prefix, name] if prefix == "connections" && !name.is_empty() => Ok(name.clone()),
        _ => bail!("invalid connection section header [{}]", segments.join(".")),
    }
}

// ---------------------------------------------------------------------------
// Zero-dependency TOML subset parser & serializer
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
enum TomlValue {
    Str(String),
    Int(i64),
    Bool(bool),
}

impl TomlValue {
    fn into_string(self) -> String {
        match self {
            Self::Str(s) => s,
            Self::Int(n) => n.to_string(),
            Self::Bool(b) => b.to_string(),
        }
    }
}

type TomlSection = (Vec<String>, BTreeMap<String, TomlValue>);

fn parse_toml_sections(input: &str) -> Result<Vec<TomlSection>> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut sections: Vec<TomlSection> = Vec::new();

    for (idx, raw_line) in input.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        if let Some(after_open) = line.strip_prefix('[') {
            let (segments, rest) = parse_section_header(after_open, line_no)?;
            ensure_only_ws_or_comment(rest, line_no)?;
            sections.push((segments, BTreeMap::new()));
            continue;
        }

        let Some((_, current_table)) = sections.last_mut() else {
            bail!("line {line_no}: key-value pair appears before any [section] header");
        };

        let (key, rest) = parse_key(line, line_no)?;
        let rest = rest.trim_start();
        let rest = rest
            .strip_prefix('=')
            .ok_or_else(|| anyhow!("line {line_no}: expected '=' after key '{key}'"))?;
        let (value, trailing) = parse_value(rest.trim_start(), line_no)?;
        ensure_only_ws_or_comment(trailing, line_no)?;
        ensure!(
            !current_table.contains_key(&key),
            "line {line_no}: duplicate key '{key}'"
        );
        current_table.insert(key, value);
    }

    Ok(sections)
}

fn parse_section_header(mut rest: &str, line_no: usize) -> Result<(Vec<String>, &str)> {
    let mut segments = Vec::new();
    loop {
        rest = rest.trim_start();
        let (seg, next) = parse_key(rest, line_no)?;
        segments.push(seg);
        rest = next.trim_start();
        if let Some(after_dot) = rest.strip_prefix('.') {
            rest = after_dot;
            continue;
        }
        if let Some(after_close) = rest.strip_prefix(']') {
            return Ok((segments, after_close));
        }
        bail!("line {line_no}: expected ']' or '.' in section header");
    }
}

fn parse_key(input: &str, line_no: usize) -> Result<(String, &str)> {
    if let Some(after) = input.strip_prefix('"') {
        return parse_double_quoted(after, line_no);
    }
    if let Some(after) = input.strip_prefix('\'') {
        return parse_single_quoted(after, line_no);
    }
    let end = input
        .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'))
        .unwrap_or(input.len());
    ensure!(end > 0, "line {line_no}: expected key name");
    Ok((input[..end].to_owned(), &input[end..]))
}

fn parse_value(input: &str, line_no: usize) -> Result<(TomlValue, &str)> {
    ensure!(!input.is_empty(), "line {line_no}: missing value after '='");
    if let Some(after) = input.strip_prefix('"') {
        let (s, rest) = parse_double_quoted(after, line_no)?;
        return Ok((TomlValue::Str(s), rest));
    }
    if let Some(after) = input.strip_prefix('\'') {
        let (s, rest) = parse_single_quoted(after, line_no)?;
        return Ok((TomlValue::Str(s), rest));
    }

    let token_end = input
        .find(|ch: char| ch.is_whitespace() || ch == '#')
        .unwrap_or(input.len());
    let token = &input[..token_end];
    let rest = &input[token_end..];

    match token {
        "true" => Ok((TomlValue::Bool(true), rest)),
        "false" => Ok((TomlValue::Bool(false), rest)),
        _ => {
            let parsed = parse_toml_int(token)
                .ok_or_else(|| anyhow!("line {line_no}: invalid TOML value '{token}'"))?;
            Ok((TomlValue::Int(parsed), rest))
        }
    }
}

fn parse_toml_int(token: &str) -> Option<i64> {
    if token.is_empty() {
        return None;
    }
    let (sign, digits) = if let Some(rest) = token.strip_prefix('+') {
        ("+", rest)
    } else if let Some(rest) = token.strip_prefix('-') {
        ("-", rest)
    } else {
        ("", token)
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
        || !digits.chars().all(|c| c.is_ascii_digit() || c == '_')
    {
        return None;
    }
    let clean: String = format!("{sign}{}", digits.replace('_', ""));
    clean.parse::<i64>().ok()
}

fn parse_single_quoted(input: &str, line_no: usize) -> Result<(String, &str)> {
    let close = input
        .find('\'')
        .ok_or_else(|| anyhow!("line {line_no}: unterminated single-quoted string"))?;
    Ok((input[..close].to_owned(), &input[close + 1..]))
}

fn parse_double_quoted(input: &str, line_no: usize) -> Result<(String, &str)> {
    let mut out = String::new();
    let mut chars = input.char_indices();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '"' => return Ok((out, &input[idx + 1..])),
            '\\' => {
                let (_, esc) = chars
                    .next()
                    .ok_or_else(|| anyhow!("line {line_no}: unterminated escape sequence"))?;
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000C}'),
                    'u' => out.push(parse_unicode_escape(&mut chars, 4, line_no)?),
                    'U' => out.push(parse_unicode_escape(&mut chars, 8, line_no)?),
                    other => bail!("line {line_no}: invalid escape sequence '\\{other}'"),
                }
            }
            other => out.push(other),
        }
    }
    bail!("line {line_no}: unterminated double-quoted string")
}

fn parse_unicode_escape(
    chars: &mut std::str::CharIndices<'_>,
    digits: usize,
    line_no: usize,
) -> Result<char> {
    let mut hex = String::with_capacity(digits);
    for _ in 0..digits {
        let (_, ch) = chars
            .next()
            .ok_or_else(|| anyhow!("line {line_no}: truncated unicode escape"))?;
        hex.push(ch);
    }
    let code = u32::from_str_radix(&hex, 16)
        .map_err(|_| anyhow!("line {line_no}: invalid unicode escape '{hex}'"))?;
    char::from_u32(code)
        .ok_or_else(|| anyhow!("line {line_no}: invalid unicode scalar value U+{code:04X}"))
}

fn ensure_only_ws_or_comment(rest: &str, line_no: usize) -> Result<()> {
    let trimmed = rest.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return Ok(());
    }
    bail!("line {line_no}: unexpected trailing tokens '{trimmed}'")
}

fn format_toml_key(key: &str) -> String {
    if !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        key.to_owned()
    } else {
        format_toml_string(key)
    }
}

fn format_toml_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn push_toml_str(out: &mut String, key: &str, value: &str) {
    out.push_str(&format_toml_key(key));
    out.push_str(" = ");
    out.push_str(&format_toml_string(value));
    out.push('\n');
}

// ---------------------------------------------------------------------------
// Schema Cache
// ---------------------------------------------------------------------------

/// Metadata for a single SQL table column.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ColumnSchema {
    pub name: String,
    #[serde(alias = "type")]
    pub dtype: String,
}

impl ColumnSchema {
    pub fn new(name: impl Into<String>, dtype: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            dtype: dtype.into(),
        }
    }
}

/// Metadata for a single SQL table or view.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TableSchema {
    pub name: String,
    #[serde(default)]
    pub columns: Vec<ColumnSchema>,
}

impl TableSchema {
    pub fn new(name: impl Into<String>, columns: Vec<ColumnSchema>) -> Self {
        Self {
            name: name.into(),
            columns,
        }
    }
}

/// Cached table and column schemas for a named SQL connection.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SchemaCache {
    pub connection: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub tables: Vec<TableSchema>,
}

impl SchemaCache {
    /// Construct a new schema cache stamped with the current UTC timestamp.
    pub fn new(connection: impl Into<String>, tables: Vec<TableSchema>) -> Self {
        Self {
            connection: connection.into(),
            updated_at: Some(chrono::Utc::now().to_rfc3339()),
            tables,
        }
    }

    /// Resolve the default schema cache directory:
    /// `$TURBOBOOK_STATE_DIR/schemas` when `TURBOBOOK_STATE_DIR` is set,
    /// otherwise `~/.cache/turbobook/schemas`.
    pub fn cache_dir() -> Result<PathBuf> {
        Self::cache_dir_from(env::var_os("TURBOBOOK_STATE_DIR"))
    }

    fn cache_dir_from(state_dir: Option<std::ffi::OsString>) -> Result<PathBuf> {
        if let Some(state_dir) = state_dir
            && !state_dir.is_empty()
        {
            return Ok(PathBuf::from(state_dir).join("schemas"));
        }
        Ok(env::home_dir()
            .context("cannot find home directory")?
            .join(".cache")
            .join("turbobook")
            .join("schemas"))
    }

    /// Resolve the cache JSON path for `connection` in the default cache directory.
    pub fn cache_path(connection: &str) -> Result<PathBuf> {
        Ok(Self::cache_path_in(&Self::cache_dir()?, connection))
    }

    /// Resolve a traversal-safe cache JSON path for `connection` inside `dir`.
    pub fn cache_path_in(dir: &Path, connection: &str) -> PathBuf {
        dir.join(format!("{}.json", safe_connection_stem(connection)))
    }

    /// Load cached schemas for `connection` from the default cache directory.
    pub fn load(connection: &str) -> Result<Option<Self>> {
        let path = Self::cache_path(connection)?;
        Self::load_from(&path)
    }

    /// Load cached schemas from an explicit file path.
    pub fn load_from(path: &Path) -> Result<Option<Self>> {
        match fs::read(path) {
            Ok(bytes) => {
                let parsed: Self = serde_json::from_slice(&bytes)
                    .with_context(|| format!("parse schema cache {}", path.display()))?;
                Ok(Some(parsed))
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err).with_context(|| format!("read schema cache {}", path.display())),
        }
    }

    /// Save this schema cache atomically to the default cache directory.
    pub fn save(&self) -> Result<PathBuf> {
        let path = Self::cache_path(&self.connection)?;
        self.save_to(&path)?;
        Ok(path)
    }

    /// Save this schema cache atomically to an explicit file path.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create schema cache dir {}", parent.display()))?;
        }
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        crate::storage::write_atomic(path, &bytes)
    }

    /// Produce a compact schema summary suitable for AI prompts, e.g.:
    /// `users(id: int, email: text), orders(id: int, user_id: int, amount: numeric)`
    ///
    /// Strictly bounded to at most `max_chars` Unicode scalar values.
    pub fn format_for_ai_context(&self, max_chars: usize) -> String {
        if max_chars == 0 || self.tables.is_empty() {
            return String::new();
        }

        let formatted_tables: Vec<String> = self
            .tables
            .iter()
            .map(|table| {
                let cols: Vec<String> = table
                    .columns
                    .iter()
                    .map(|col| format!("{}: {}", col.name, col.dtype))
                    .collect();
                format!("{}({})", table.name, cols.join(", "))
            })
            .collect();

        let full = formatted_tables.join(", ");
        if full.chars().count() <= max_chars {
            return full;
        }

        // Include as many complete tables as fit while reserving room for ", ..."
        // when subsequent tables are omitted.
        let mut out = String::new();
        let mut out_chars = 0usize;

        for (idx, table_str) in formatted_tables.iter().enumerate() {
            let sep = if idx == 0 { "" } else { ", " };
            let remaining_after = idx + 1 < formatted_tables.len();
            let suffix = if remaining_after { ", ..." } else { "" };
            let candidate_chars = out_chars
                + sep.chars().count()
                + table_str.chars().count()
                + suffix.chars().count();

            if candidate_chars <= max_chars {
                out.push_str(sep);
                out.push_str(table_str);
                out_chars += sep.chars().count() + table_str.chars().count();
            } else {
                if idx == 0 {
                    // Even the first table exceeds max_chars; truncate gracefully.
                    return truncate_with_ellipsis(&self.tables[0], max_chars);
                }
                if out_chars + 5 <= max_chars {
                    out.push_str(", ...");
                } else if out_chars + 3 <= max_chars {
                    out.push_str("...");
                }
                return out;
            }
        }

        out
    }
}

fn truncate_with_ellipsis(table: &TableSchema, max_chars: usize) -> String {
    if max_chars <= 3 {
        return table.name.chars().take(max_chars).collect();
    }
    // Try fitting `name(col1: t1, ...)` cleanly on column boundaries first.
    let prefix = format!("{}(", table.name);
    let prefix_len = prefix.chars().count();
    if prefix_len + 4 <= max_chars {
        let mut out = prefix;
        let mut len = prefix_len;
        let mut added = 0usize;
        for col in &table.columns {
            let col_str = format!("{}: {}", col.name, col.dtype);
            let sep = if added == 0 { "" } else { ", " };
            // Always reserve space for ", ...)" (6 chars) after the last included column.
            let needed = len + sep.chars().count() + col_str.chars().count() + 6;
            if needed <= max_chars {
                out.push_str(sep);
                out.push_str(&col_str);
                len += sep.chars().count() + col_str.chars().count();
                added += 1;
            } else {
                break;
            }
        }
        if added > 0 {
            out.push_str(", ...)");
            return out;
        }
        out.push_str("...)");
        return out;
    }

    let mut truncated: String = table.name.chars().take(max_chars - 3).collect();
    truncated.push_str("...");
    truncated
}

fn safe_connection_stem(connection: &str) -> String {
    let is_plain_safe = !connection.is_empty()
        && !connection.starts_with('.')
        && !connection.contains("..")
        && connection
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));

    if is_plain_safe {
        return connection.to_owned();
    }

    let cleaned: String = connection
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let digest = format!("{:x}", Sha256::digest(connection.as_bytes()));
    let prefix = cleaned.trim_matches('_');
    if prefix.is_empty() {
        format!("conn_{}", &digest[..12])
    } else {
        format!("{prefix}_{}", &digest[..8])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_parses_postgres_duckdb_sqlite_snowflake_comments_and_quotes() -> Result<()> {
        let toml = r#"
# Global comment about Turbobook SQL connections

[warehouse] # inline comment on section
type = "postgres"
host = "db.internal.example.com"
port = 5_432 # underscore separator
database = "analytics"
user = "readonly"
password_env = "ANALYTICS_PG_PASSWORD"
ssl_mode = "require"
connect_timeout = 15
read_only = true

[connections.local_file]
kind = 'duckdb'
path = '/tmp/my #1/data.duckdb' # hash inside literal string must stay

[notes_db]
type = "sqlite"
path = "/var/data/notes\tdb.sqlite"

[snow]
type = "snowflake"
account = "xy12345.us-east-1"
warehouse = "COMPUTE_WH"
database = "PROD"
user = "analyst"
authenticator = "externalbrowser"
role = "ANALYST_ROLE"
"#;

        let conns = parse_connections(toml)?;
        assert_eq!(conns.len(), 4);

        let pg = &conns[0];
        assert_eq!(pg.name, "warehouse");
        assert_eq!(pg.kind, ConnectionKind::Postgres);
        assert_eq!(pg.host.as_deref(), Some("db.internal.example.com"));
        assert_eq!(pg.port, Some(5432));
        assert_eq!(pg.database.as_deref(), Some("analytics"));
        assert_eq!(pg.user.as_deref(), Some("readonly"));
        assert_eq!(pg.password_env.as_deref(), Some("ANALYTICS_PG_PASSWORD"));
        assert_eq!(pg.ssl_mode.as_deref(), Some("require"));
        assert_eq!(
            pg.extra.get("connect_timeout").map(String::as_str),
            Some("15")
        );
        assert_eq!(pg.extra.get("read_only").map(String::as_str), Some("true"));

        let duck = &conns[1];
        assert_eq!(duck.name, "local_file");
        assert_eq!(duck.kind, ConnectionKind::Duckdb);
        assert_eq!(duck.path.as_deref(), Some("/tmp/my #1/data.duckdb"));

        let sqlite = &conns[2];
        assert_eq!(sqlite.name, "notes_db");
        assert_eq!(sqlite.kind, ConnectionKind::Sqlite);
        assert_eq!(sqlite.path.as_deref(), Some("/var/data/notes\tdb.sqlite"));

        let snow = &conns[3];
        assert_eq!(snow.name, "snow");
        assert_eq!(snow.kind, ConnectionKind::Snowflake);
        assert_eq!(snow.account.as_deref(), Some("xy12345.us-east-1"));
        assert_eq!(snow.warehouse.as_deref(), Some("COMPUTE_WH"));
        assert_eq!(snow.authenticator.as_deref(), Some("externalbrowser"));
        assert_eq!(
            snow.extra.get("role").map(String::as_str),
            Some("ANALYST_ROLE")
        );

        // Verify round-trip serialization preserves every field identically.
        let serialized = serialize_connections(&conns);
        let reparsed = parse_connections(&serialized)?;
        assert_eq!(reparsed, conns);

        Ok(())
    }

    #[test]
    fn toml_rejects_malformed_inputs_with_errors() {
        let bad_cases = [
            // Key before any section
            "type = \"duckdb\"\n",
            // Missing type/kind
            "[orphan]\nhost = \"localhost\"\n",
            // Unknown kind
            "[bad]\ntype = \"oracle\"\n",
            // Unterminated string
            "[bad]\ntype = \"postgres\n",
            // Invalid port
            "[bad]\ntype = \"postgres\"\nport = 70000\n",
            // Duplicate section
            "[dup]\ntype = \"duckdb\"\n[dup]\ntype = \"sqlite\"\n",
            // Duplicate key
            "[dup]\ntype = \"duckdb\"\npath = \"a\"\npath = \"b\"\n",
            // Unclosed header
            "[unclosed\ntype = \"duckdb\"\n",
            // Invalid escape
            "[bad]\ntype = \"sqlite\"\npath = \"\\q\"\n",
            // Trailing junk after value
            "[bad]\ntype = \"duckdb\" extra\n",
        ];

        for case in bad_cases {
            assert!(
                parse_connections(case).is_err(),
                "expected parse error for input:\n{case}"
            );
        }
    }

    #[test]
    fn load_connections_returns_empty_when_missing_and_reads_override_file() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let missing = tmp.path().join("does-not-exist.toml");
        assert!(load_connections(Some(&missing))?.is_empty());

        let local = default_local_connection();
        assert_eq!(local.name, "local");
        assert_eq!(local.kind, ConnectionKind::Duckdb);
        assert_eq!(local.path.as_deref(), Some(":memory:"));

        let saved_path = tmp.path().join("connections.toml");
        save_connections(Some(&saved_path), std::slice::from_ref(&local))?;

        let resolved = default_connections_path_from(Some(saved_path.clone().into_os_string()))?;
        assert_eq!(resolved, saved_path);
        let loaded = load_connections(Some(&resolved))?;

        assert_eq!(loaded, vec![local]);
        Ok(())
    }

    #[test]
    fn colab_checks_engine_before_password_resolution_and_limits_the_spec() -> Result<()> {
        let mut c = default_local_connection();
        c.kind = ConnectionKind::Postgres;
        c.password_env = Some("MUST_NOT_RESOLVE_THIS".into());
        c.host = Some("private-host".into());
        let message = c.worker_spec(true).unwrap_err().to_string();
        assert!(message.contains("only DuckDB and SQLite"), "{message}");
        c.kind = ConnectionKind::Duckdb;
        assert_eq!(
            c.worker_spec(true)?,
            serde_json::json!({"name":"local","type":"duckdb","path":":memory:"})
        );
        Ok(())
    }

    #[test]
    fn resolve_runtime_spec_resolves_password_env_and_password_cmd() -> Result<()> {
        let var_name = "TURBOBOOK_TEST_DB_SECRET_9481";

        let mut pg = ConnectionConfig {
            name: "prod_pg".into(),
            kind: ConnectionKind::Postgres,
            path: None,
            host: Some("db.example.com".into()),
            port: Some(5432),
            database: Some("app".into()),
            user: Some("svc".into()),
            password_env: Some(var_name.into()),
            password_cmd: None,
            ssl_mode: Some("verify-full".into()),
            account: None,
            warehouse: None,
            authenticator: None,
            extra: BTreeMap::from([("schema".into(), "public".into())]),
        };

        let spec = pg.resolve_runtime_spec_with_env(
            Instant::now() + DEFAULT_PASSWORD_CMD_TIMEOUT,
            |key| {
                assert_eq!(key, var_name);
                Ok("env-secret-value".into())
            },
        )?;

        assert_eq!(spec["name"], "prod_pg");
        assert_eq!(spec["type"], "postgres");
        assert_eq!(spec["host"], "db.example.com");
        assert_eq!(spec["port"], 5432);
        assert_eq!(spec["database"], "app");
        assert_eq!(spec["user"], "svc");
        assert_eq!(spec["password"], "env-secret-value");
        assert_eq!(spec["ssl_mode"], "verify-full");
        assert_eq!(spec["extra"]["schema"], "public");
        assert!(spec.get("password_env").is_none());
        assert!(spec.get("password_cmd").is_none());

        // Missing env var produces an error.
        assert!(pg.resolve_runtime_spec().is_err());

        // Resolve via password_cmd (trimmed stdout).
        pg.password_env = None;
        pg.password_cmd = Some("printf '  cmd-secret-42\\n'".into());
        let cmd_spec = pg.resolve_runtime_spec()?;
        assert_eq!(cmd_spec["password"], "cmd-secret-42");

        // Failing password_cmd returns an error without leaking stdout.
        pg.password_cmd = Some("printf 'leaked-token'; echo 'boom' >&2; exit 2".into());
        let err = pg.resolve_runtime_spec().unwrap_err().to_string();
        assert!(err.contains("exited with status 2"));
        assert!(err.contains("boom"));
        assert!(!err.contains("leaked-token"));

        // Timeout is enforced cleanly even for multi-command subshells (process group kill).
        pg.password_cmd = Some("sleep 5; echo never".into());
        let start = Instant::now();
        let timeout_err = pg
            .resolve_runtime_spec_with_timeout(Duration::from_millis(80))
            .unwrap_err()
            .to_string();
        assert!(timeout_err.contains("timed out"));
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "process group kill should return immediately after timeout"
        );

        // Specifying both password_env and password_cmd is rejected.
        pg.password_env = Some("SOME_VAR".into());
        pg.password_cmd = Some("echo hi".into());
        assert!(pg.resolve_runtime_spec().is_err());

        Ok(())
    }

    #[test]
    fn secrets_are_redacted_in_debug_display_and_runtime_spec() {
        let conn = ConnectionConfig {
            name: "warehouse".into(),
            kind: ConnectionKind::Postgres,
            path: Some("postgres://alice:super-secret-url-pass@db.example.com/prod".into()),
            host: Some("db.example.com".into()),
            port: Some(5432),
            database: Some("prod".into()),
            user: Some("alice".into()),
            password_env: Some("PROD_DB_SECRET_ENV".into()),
            password_cmd: Some("op read op://vault/db/hunter2".into()),
            ssl_mode: Some("require".into()),
            account: None,
            warehouse: None,
            authenticator: None,
            extra: BTreeMap::from([
                ("api_token".into(), "tok_live_99999".into()),
                ("private_key".into(), "BEGIN_SECRET_KEY".into()),
                ("schema".into(), "analytics".into()),
            ]),
        };

        let dbg = format!("{conn:?}");
        assert!(
            !dbg.contains("super-secret-url-pass"),
            "url pass leaked: {dbg}"
        );
        assert!(
            !dbg.contains("PROD_DB_SECRET_ENV"),
            "password_env leaked: {dbg}"
        );
        assert!(!dbg.contains("hunter2"), "password_cmd leaked: {dbg}");
        assert!(!dbg.contains("tok_live_99999"), "api_token leaked: {dbg}");
        assert!(
            !dbg.contains("BEGIN_SECRET_KEY"),
            "private_key leaked: {dbg}"
        );
        assert!(dbg.contains("[REDACTED]"));
        assert!(dbg.contains("analytics"));

        let disp = format!("{conn}");
        assert!(
            !disp.contains("super-secret-url-pass"),
            "url pass leaked in display: {disp}"
        );
        assert!(!disp.contains("hunter2"));
        assert!(!disp.contains("tok_live_99999"));
        assert!(disp.contains("warehouse"));

        let raw_spec = serde_json::json!({
            "name": "warehouse",
            "type": "postgres",
            "password": "resolved-secret-password",
            "extra": {
                "api_token": "tok_live_99999",
                "schema": "analytics"
            }
        });
        let redacted = redact_runtime_spec(&raw_spec);
        assert_eq!(redacted["password"], "[REDACTED]");
        assert_eq!(redacted["extra"]["api_token"], "[REDACTED]");
        assert_eq!(redacted["extra"]["schema"], "analytics");
    }

    #[test]
    fn schema_cache_save_load_and_ai_context_formatting() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cache = SchemaCache::new(
            "analytics",
            vec![
                TableSchema::new(
                    "users",
                    vec![
                        ColumnSchema::new("id", "int"),
                        ColumnSchema::new("email", "text"),
                    ],
                ),
                TableSchema::new(
                    "orders",
                    vec![
                        ColumnSchema::new("id", "int"),
                        ColumnSchema::new("user_id", "int"),
                        ColumnSchema::new("amount", "numeric"),
                    ],
                ),
            ],
        );

        let path = SchemaCache::cache_path_in(tmp.path(), "analytics");
        assert_eq!(path, tmp.path().join("analytics.json"));
        assert_eq!(SchemaCache::load_from(&path)?, None);

        cache.save_to(&path)?;
        let loaded = SchemaCache::load_from(&path)?.expect("schema cache should exist");
        assert_eq!(loaded, cache);

        // Traversal-attempting connection name stays safely inside cache dir.
        let unsafe_path = SchemaCache::cache_path_in(tmp.path(), "../escape/conn");
        assert_eq!(unsafe_path.parent(), Some(tmp.path()));

        // Full AI context summary matches exact compact format.
        let full = cache.format_for_ai_context(500);
        assert_eq!(
            full,
            "users(id: int, email: text), orders(id: int, user_id: int, amount: numeric)"
        );

        // Bounded AI context respects max_chars cleanly on table boundary.
        let bounded = cache.format_for_ai_context(40);
        assert_eq!(bounded, "users(id: int, email: text), ...");
        assert!(bounded.chars().count() <= 40);

        // Exhaustively verify every tight budget never exceeds max_chars.
        for limit in 0..=80 {
            let s = cache.format_for_ai_context(limit);
            assert!(
                s.chars().count() <= limit,
                "limit={limit} exceeded by '{s}' (len={})",
                s.chars().count()
            );
        }

        // Verify TURBOBOOK_STATE_DIR override routes cache_dir_from() under state_dir/schemas.
        let resolved_dir = SchemaCache::cache_dir_from(Some(tmp.path().as_os_str().to_owned()))?;
        assert_eq!(resolved_dir, tmp.path().join("schemas"));
        let saved_path = SchemaCache::cache_path_in(&resolved_dir, "analytics");
        cache.save_to(&saved_path)?;
        let reloaded = SchemaCache::load_from(&saved_path)?;
        assert_eq!(
            saved_path,
            tmp.path().join("schemas").join("analytics.json")
        );
        assert_eq!(reloaded, Some(cache));

        Ok(())
    }

    #[test]
    fn password_cmd_with_background_child_inheriting_stdout_aborts_within_deadline() -> Result<()> {
        let conn = ConnectionConfig {
            name: "slow_pipe_pg".into(),
            kind: ConnectionKind::Postgres,
            path: None,
            host: Some("db.example.com".into()),
            port: Some(5432),
            database: Some("app".into()),
            user: Some("svc".into()),
            password_env: None,
            // Background child inherits stdout/stderr pipe FDs while the parent shell exits immediately!
            password_cmd: Some("echo secret; (sleep 2 &) ; exit 0".into()),
            ssl_mode: None,
            account: None,
            warehouse: None,
            authenticator: None,
            extra: BTreeMap::new(),
        };

        let started = Instant::now();
        let err = conn
            .resolve_for_worker_with_deadline(false, started + Duration::from_millis(120))
            .expect_err("inherited stdout FD from background child must abort at deadline");
        let elapsed = started.elapsed();
        assert_eq!(
            err.downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(ErrorKind::TimedOut),
            "expected TimedOut error, got {err:#}"
        );
        assert!(
            elapsed < Duration::from_millis(700),
            "password_cmd with lingering stdout descendant must abort near 120ms deadline instead of waiting 2s, took {elapsed:?}"
        );

        // Verify a normal fast password_cmd still succeeds cleanly under deadline.
        let fast = ConnectionConfig {
            password_cmd: Some("printf '  super-secret\\n'".into()),
            ..conn
        };
        let spec =
            fast.resolve_for_worker_with_deadline(false, Instant::now() + Duration::from_secs(2))?;
        assert_eq!(spec["password"], "super-secret");
        Ok(())
    }
}
