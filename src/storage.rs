use crate::protocol::{Actor, Cell, CellKind, Draft, Output};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Notebook {
    #[serde(deserialize_with = "version_one")]
    pub version: u32,
    #[serde(default)]
    pub metadata: Map<String, Value>,
    pub cells: Vec<StoredCell>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for Notebook {
    fn default() -> Self {
        Self {
            version: 1,
            metadata: Map::new(),
            cells: Vec::new(),
            extra: Map::new(),
        }
    }
}

fn version_one<'de, D: serde::Deserializer<'de>>(de: D) -> Result<u32, D::Error> {
    let version = Value::deserialize(de)?;
    if version.as_u64() == Some(1) || version.as_str() == Some("1") {
        return Ok(1);
    }
    Err(serde::de::Error::custom(format!(
        "unsupported .tb version {version}"
    )))
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct StoredCell {
    pub id: String,
    #[serde(default, rename = "type", deserialize_with = "cell_kind")]
    pub kind: CellKind,
    pub source: String,
    #[serde(default, deserialize_with = "nullable_outputs")]
    pub outputs: Vec<Output>,
    #[serde(default)]
    pub meta: Map<String, Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn cell_kind<'de, D: serde::Deserializer<'de>>(de: D) -> Result<CellKind, D::Error> {
    let kind = String::deserialize(de)?;
    match kind.as_str() {
        "" | "code" => Ok(CellKind::Code),
        "markdown" => Ok(CellKind::Markdown),
        other => Err(serde::de::Error::custom(format!(
            "unsupported cell type {other}"
        ))),
    }
}

fn nullable_outputs<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Vec<Output>, D::Error> {
    Ok(Option::deserialize(de)?.unwrap_or_default())
}

impl StoredCell {
    #[cfg(test)]
    pub fn new(source: String) -> Self {
        Self::new_with_kind(CellKind::Code, source)
    }

    pub fn new_with_kind(kind: CellKind, source: String) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            kind,
            source,
            outputs: vec![],
            meta: Map::new(),
            extra: Map::new(),
        }
    }

    pub fn source_revision(&self) -> u64 {
        self.meta
            .get("turbobook_source_revision")
            .and_then(Value::as_u64)
            .filter(|revision| *revision > 0)
            .unwrap_or(1)
    }

    pub fn set_source_revision(&mut self, revision: u64) {
        self.meta
            .insert("turbobook_source_revision".into(), Value::from(revision));
    }

    pub fn record_result(&mut self, revision: u64, actor: &Actor) {
        self.meta
            .insert("turbobook_result_actor".into(), serde_json::json!(actor));
        self.meta
            .insert("turbobook_result_revision".into(), Value::from(revision));
    }

    pub fn result_actor(&self) -> Option<Actor> {
        let value = self.meta.get("turbobook_result_actor")?;
        Actor::deserialize(value).ok()
    }

    pub fn result_revision(&self) -> Option<u64> {
        self.meta
            .get("turbobook_result_revision")
            .and_then(Value::as_u64)
    }

    pub fn exec_count(&self) -> Option<u64> {
        self.meta.get("exec_count").and_then(Value::as_u64)
    }

    pub fn exec_ms(&self) -> Option<u64> {
        self.meta.get("exec_ms").and_then(Value::as_u64)
    }

    pub fn clear_result(&mut self) {
        self.outputs.clear();
        self.meta.remove("exec_count");
        self.meta.remove("exec_ms");
        self.meta.remove("turbobook_result_actor");
        self.meta.remove("turbobook_result_revision");
    }

    pub fn view(&self, revision: u64, result: Option<u64>, previous: bool) -> Cell {
        Cell {
            id: self.id.clone(),
            kind: self.kind,
            source: self.source.clone(),
            revision,
            outputs: self.outputs.clone(),
            result_revision: result.or_else(|| self.result_revision()),
            result_actor: self.result_actor(),
            previous_session: previous,
            exec_count: self.exec_count(),
            exec_ms: self.exec_ms(),
        }
    }
}

pub(crate) fn read_notebook(path: &Path) -> Result<(Notebook, String)> {
    let data = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let notebook: Notebook =
        serde_json::from_slice(&data).with_context(|| format!("parse {}", path.display()))?;
    let mut ids = HashSet::new();
    for cell in &notebook.cells {
        ensure!(
            !cell.id.is_empty() && ids.insert(&cell.id),
            "invalid or duplicate cell ID"
        );
    }
    Ok((notebook, digest(&data)))
}

pub(crate) fn notebook_bytes(notebook: &mut Notebook) -> Result<Vec<u8>> {
    let now = chrono::Utc::now().to_rfc3339();
    notebook
        .metadata
        .entry("created")
        .or_insert_with(|| Value::String(now.clone()));
    notebook
        .metadata
        .insert("modified".into(), Value::String(now));
    json_bytes(notebook)
}

pub(crate) fn digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

/// Resolve an existing path or a new filename under an existing directory.
pub fn absolute(path: &Path) -> Result<PathBuf> {
    let path = std::path::absolute(path)?;
    match path.canonicalize() {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            if fs::symlink_metadata(&path).is_ok() {
                return Err(error).with_context(|| format!("resolve {}", path.display()));
            }
            let parent = path
                .parent()
                .context("notebook path needs a parent")?
                .canonicalize()?;
            Ok(parent.join(
                path.file_name()
                    .context("notebook path needs a file name")?,
            ))
        }
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn read_optional<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(
            serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?,
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn json_bytes(value: &impl Serialize) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub(crate) fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    write_atomic(path, &json_bytes(value)?)
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("path needs a parent")?;
    let mut file = NamedTempFile::new_in(parent)?;
    if let Ok(metadata) = fs::metadata(path) {
        file.as_file().set_permissions(metadata.permissions())?;
    }
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)
        .with_context(|| format!("replace {}", path.display()))?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

pub(crate) fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Recovery {
    pub path: Option<PathBuf>,
    pub base_hash: Option<String>,
    #[serde(default)]
    pub next_hash: Option<String>,
    pub notebook: Notebook,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edits: Vec<crate::history::StoredEdit>,
    #[serde(default)]
    pub revisions: HashMap<String, u64>,
    pub drafts: Vec<Draft>,
    pub active: Option<String>,
    #[serde(default)]
    pub unknown_runs: Vec<String>,
}

pub(crate) fn lock(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    file.lock()?;
    Ok(file)
}

pub(crate) fn private_dir(path: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            use std::os::unix::fs::MetadataExt;
            let metadata = fs::symlink_metadata(path)?;
            ensure!(
                metadata.is_dir()
                    && metadata.mode() & 0o077 == 0
                    && metadata.uid() == unsafe { libc::getuid() },
                "insecure runtime directory {}",
                path.display()
            );
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

use std::os::unix::fs::DirBuilderExt;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Recent {
    path: PathBuf,
    opened_at: String,
}

pub fn state_dir() -> Result<PathBuf> {
    match std::env::var_os("TURBOBOOK_STATE_DIR") {
        Some(root) => Ok(std::path::absolute(root)?),
        None => Ok(std::env::home_dir()
            .context("cannot find home directory")?
            .join(".turbobook")),
    }
}

pub(crate) fn recovery_dir() -> Result<PathBuf> {
    let state = state_dir()?;
    fs::create_dir_all(&state)?;
    let path = state.join("recovery");
    private_dir(&path)?;
    Ok(path)
}

fn legacy_recent(state: &Path) -> Result<Vec<Recent>> {
    Ok(read_optional::<Vec<Value>>(&state.join("recent.json"))?
        .unwrap_or_default()
        .into_iter()
        .filter_map(|value| {
            let path = value.get("path")?.as_str()?.into();
            let opened_at = value
                .get("openedAt")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            Some(Recent { path, opened_at })
        })
        .collect())
}

fn update_recent(state: &Path, opened: Option<&Path>) -> Result<Vec<Recent>> {
    let index = state.join("native-recent.json");
    if opened.is_none()
        && let Some(entries) = read_optional(&index)?
    {
        return Ok(entries);
    }

    fs::create_dir_all(state)?;
    let _lock = lock(&state.join("native-recent.lock"))?;
    let mut entries = match (opened, read_optional(&index)?) {
        (None, Some(entries)) => return Ok(entries),
        (Some(_), Some(entries)) => entries,
        (_, None) => legacy_recent(state)?,
    };
    if let Some(path) = opened {
        entries.retain(|entry| entry.path != path);
        entries.insert(
            0,
            Recent {
                path: path.to_owned(),
                opened_at: chrono::Utc::now().to_rfc3339(),
            },
        );
    }
    entries.truncate(20);
    write_json(&index, &entries)?;
    Ok(entries)
}

pub(crate) fn recent() -> Result<Vec<PathBuf>> {
    Ok(update_recent(&state_dir()?, None)?
        .into_iter()
        .map(|entry| entry.path)
        .collect())
}

pub(crate) fn add_recent(path: &Path) -> Result<()> {
    update_recent(&state_dir()?, Some(path))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_recent_moves_existing_entry_to_front() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = dir.path().join("state");
        let first = absolute(&dir.path().join("first.tb"))?;
        let second = absolute(&dir.path().join("second.tb"))?;
        update_recent(&state, Some(&first))?;
        update_recent(&state, Some(&second))?;
        let listed: Vec<_> = update_recent(&state, None)?
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        assert_eq!(listed, vec![second.clone(), first.clone()]);
        update_recent(&state, Some(&first))?;
        let reordered: Vec<_> = update_recent(&state, None)?
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        assert_eq!(reordered, vec![first, second]);
        Ok(())
    }
}
