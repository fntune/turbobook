//! Session runtime registry, Unix socket addressing, JSON-line framing, and validated hex IDs.

use crate::{protocol::Lifetime, python::find_python_candidate, storage};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io::{self, BufRead, Read, Write},
    os::unix::{ffi::OsStrExt, net::UnixStream},
    path::{Path, PathBuf},
};

pub(crate) const MAX_FRAME: u64 = 64 * 1024 * 1024;

/// Validated 32-character ASCII hexadecimal identifier (session, checkpoint, run, or execution ID).
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize)]
#[serde(transparent)]
pub struct HexId32(String);

impl HexId32 {
    pub fn is_valid(raw: &str) -> bool {
        raw.len() == 32 && raw.bytes().all(|byte| byte.is_ascii_hexdigit())
    }

    pub fn parse(raw: &str) -> Result<Self> {
        ensure!(Self::is_valid(raw), "invalid 32-hex identifier");
        Ok(Self(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

impl std::fmt::Display for HexId32 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for HexId32 {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Validated 64-character lowercase hexadecimal SHA-256 digest.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize)]
#[serde(transparent)]
pub struct Sha256Hex(String);

impl Sha256Hex {
    pub fn is_valid_lowercase(raw: &str) -> bool {
        raw.len() == 64
            && raw
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    }

    pub fn is_valid_hex(raw: &str) -> bool {
        raw.len() == 64 && raw.bytes().all(|byte| byte.is_ascii_hexdigit())
    }

    pub fn parse(raw: &str) -> Result<Self> {
        ensure!(Self::is_valid_lowercase(raw), "invalid SHA-256 hex digest");
        Ok(Self(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

impl std::fmt::Display for Sha256Hex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for Sha256Hex {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

pub(crate) fn validate_id(id: &str) -> Result<()> {
    ensure!(HexId32::is_valid(id), "invalid session ID");
    Ok(())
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connections_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_cache_dir: Option<PathBuf>,
}

impl Config {
    pub(crate) fn new(
        id: String,
        root: PathBuf,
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
            id,
            root,
            path,
            lifetime,
            explicit_python,
            python,
            cwd,
            state_dir: None,
            connections_path: None,
            schema_cache_dir: None,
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

pub(crate) fn root() -> Result<PathBuf> {
    #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
    use anyhow::Context as _;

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

pub(crate) fn registry_lock(root: &Path) -> Result<storage::FileLock> {
    storage::lock_guard(&root.join("registry.lock"))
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

// macOS reserves 104 bytes for the address including the terminating NUL.
// Sandbox container paths include the account name and the bundle identifier.
pub(crate) fn compact_sockets(root: &Path) -> bool {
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

pub(crate) fn config_path(root: &Path, id: &str) -> PathBuf {
    root.join(format!("{id}.server"))
}

pub(crate) fn cleanup_session_files(root: &Path, id: &str) -> Result<()> {
    storage::remove(&session_socket(root, id))?;
    storage::remove(&config_path(root, id))
}

pub(crate) fn is_session_alive(root: &Path, id: &str) -> bool {
    HexId32::is_valid(id) && UnixStream::connect(session_socket(root, id)).is_ok()
}

pub(crate) fn lookup_live_session_id(root: &Path, path: &Path) -> Result<Option<String>> {
    let Some(id) = storage::read_optional::<String>(&binding(root, path))? else {
        return Ok(None);
    };
    validate_id(&id)?;
    Ok(UnixStream::connect(session_socket(root, &id))
        .is_ok()
        .then_some(id))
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

pub(crate) fn receive_with_limit<T: DeserializeOwned>(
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_id_and_sha256_validators_reject_malformed_inputs() {
        let valid_32 = "0123456789abcdef0123456789abcdef";
        assert!(HexId32::parse(valid_32).is_ok());
        assert!(HexId32::parse("short").is_err());
        assert!(HexId32::parse("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz").is_err());

        let valid_64 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert!(Sha256Hex::parse(valid_64).is_ok());
        assert!(Sha256Hex::parse(&valid_64.to_ascii_uppercase()).is_err());
        assert!(Sha256Hex::is_valid_hex(&valid_64.to_ascii_uppercase()));
        assert!(!Sha256Hex::is_valid_hex("short"));
    }
}
