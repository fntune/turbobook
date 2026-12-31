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

pub(crate) const EXECUTION_HISTORY_KEY: &str = "turbobook_execution_history";

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Notebook {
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

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct StoredCell {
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
        "sql" => Ok(CellKind::Sql),
        other => Err(serde::de::Error::custom(format!(
            "unsupported cell type {other}"
        ))),
    }
}

fn nullable_outputs<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Vec<Output>, D::Error> {
    Ok(Option::deserialize(de)?.unwrap_or_default())
}

impl StoredCell {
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

    pub fn set_result_revision(&mut self, revision: u64) {
        self.meta
            .insert("turbobook_result_revision".into(), Value::from(revision));
    }

    pub fn exec_count(&self) -> Option<u64> {
        self.meta.get("exec_count").and_then(Value::as_u64)
    }

    pub fn exec_ms(&self) -> Option<u64> {
        self.meta.get("exec_ms").and_then(Value::as_u64)
    }

    pub fn sql_connection(&self) -> Option<String> {
        self.meta
            .get("connection")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    }

    pub fn set_sql_connection(&mut self, connection: Option<String>) {
        match connection.filter(|value| !value.is_empty()) {
            Some(value) => {
                self.meta.insert("connection".into(), Value::String(value));
            }
            None => {
                self.meta.remove("connection");
            }
        }
    }

    pub fn sql_into(&self) -> Option<String> {
        self.meta
            .get("into")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    }

    pub fn set_sql_into(&mut self, into: Option<String>) {
        match into.filter(|value| !value.is_empty()) {
            Some(value) => {
                self.meta.insert("into".into(), Value::String(value));
            }
            None => {
                self.meta.remove("into");
            }
        }
    }

    pub fn collapsed(&self) -> bool {
        self.meta
            .get("collapsed")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    pub fn set_collapsed(&mut self, collapsed: bool) {
        if collapsed {
            self.meta.insert("collapsed".into(), Value::Bool(true));
        } else {
            self.meta.remove("collapsed");
        }
    }

    pub fn output_collapsed(&self) -> bool {
        self.meta
            .get("output_collapsed")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    pub fn set_output_collapsed(&mut self, collapsed: bool) {
        if collapsed {
            self.meta
                .insert("output_collapsed".into(), Value::Bool(true));
        } else {
            self.meta.remove("output_collapsed");
        }
    }

    pub fn cell_view(&self) -> Option<String> {
        self.meta
            .get("ipynb")
            .and_then(Value::as_object)
            .and_then(|ipynb| ipynb.get("cellView"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    }

    pub fn clear_result(&mut self) {
        self.outputs.clear();
        self.meta.remove("exec_count");
        self.meta.remove("exec_ms");
        self.meta.remove("turbobook_result_actor");
        self.meta.remove("turbobook_result_revision");
    }

    pub fn view(&self, revision: u64, result: Option<u64>, previous: bool) -> Cell {
        let mut cell = self.source_view(revision, result, previous);
        cell.outputs = self.outputs.clone();
        cell
    }

    pub(crate) fn source_view(&self, revision: u64, result: Option<u64>, previous: bool) -> Cell {
        Cell {
            id: self.id.clone(),
            kind: self.kind,
            source: self.source.clone(),
            revision,
            outputs: Vec::new(),
            result_revision: result.or_else(|| self.result_revision()),
            result_actor: self.result_actor(),
            previous_session: previous,
            exec_count: self.exec_count(),
            exec_ms: self.exec_ms(),
            collapsed: self.collapsed(),
            output_collapsed: self.output_collapsed(),
            sql_connection: self.sql_connection(),
            sql_into: self.sql_into(),
            cell_view: self.cell_view(),
        }
    }
}

pub fn is_ipynb_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("ipynb"))
}

pub(crate) fn validate_notebook_cell_ids(notebook: &Notebook) -> Result<()> {
    let mut ids = HashSet::new();
    for cell in &notebook.cells {
        ensure!(
            !cell.id.is_empty() && ids.insert(cell.id.as_str()),
            "invalid or duplicate cell ID"
        );
    }
    Ok(())
}

pub fn decode_tb_bytes(data: &[u8]) -> Result<Notebook> {
    let notebook: Notebook = serde_json::from_slice(data).context("parse .tb notebook")?;
    validate_notebook_cell_ids(&notebook)?;
    Ok(notebook)
}

pub fn decode_notebook_bytes_for_path(path: &Path, data: &[u8]) -> Result<Notebook> {
    if is_ipynb_path(path) {
        let document: Value =
            serde_json::from_slice(data).with_context(|| format!("parse {}", path.display()))?;
        let notebook = crate::ipynb::parse_ipynb(&document)
            .with_context(|| format!("convert {}", path.display()))?;
        validate_notebook_cell_ids(&notebook)?;
        Ok(notebook)
    } else {
        decode_tb_bytes(data).with_context(|| format!("parse {}", path.display()))
    }
}

pub fn read_notebook(path: &Path) -> Result<(Notebook, String)> {
    let data = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let notebook = decode_notebook_bytes_for_path(path, &data)?;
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

pub(crate) fn notebook_bytes_for_path(path: &Path, notebook: &mut Notebook) -> Result<Vec<u8>> {
    if is_ipynb_path(path) {
        crate::ipynb::build_ipynb_bytes(notebook)
    } else {
        notebook_bytes(notebook)
    }
}

pub fn write_notebook(path: &Path, notebook: &mut Notebook) -> Result<String> {
    let bytes = notebook_bytes_for_path(path, notebook)?;
    write_atomic(path, &bytes)?;
    Ok(digest(&bytes))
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

pub(crate) fn write_json_checked(
    path: &Path,
    value: &impl Serialize,
) -> std::result::Result<(), AtomicWriteError> {
    let bytes = json_bytes(value).map_err(|source| AtomicWriteError {
        replaced: false,
        source,
    })?;
    write_atomic_checked(path, &bytes)
}

#[derive(Debug)]
pub struct AtomicWriteError {
    pub replaced: bool,
    pub source: anyhow::Error,
}

impl std::fmt::Display for AtomicWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.source)
    }
}

impl std::error::Error for AtomicWriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    write_atomic_checked(path, bytes).map_err(|err| err.source)
}

pub fn write_atomic_checked(
    path: &Path,
    bytes: &[u8],
) -> std::result::Result<(), AtomicWriteError> {
    let pre_err = |source: anyhow::Error| AtomicWriteError {
        replaced: false,
        source,
    };
    let post_err = |source: anyhow::Error| AtomicWriteError {
        replaced: true,
        source,
    };
    #[cfg(test)]
    if let Some(err) = take_pre_persist_write_fault(path) {
        return Err(pre_err(err));
    }
    let parent = path
        .parent()
        .context("path needs a parent")
        .map_err(pre_err)?;
    let mut file = match NamedTempFile::new_in(parent) {
        Ok(file) => file,
        // An Open panel can grant access to the file alone. Foundation can stage
        // the atomic replacement without creating a sibling in that directory.
        #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            return replace_selected_file(path, bytes).map_err(pre_err);
        }
        Err(error) => return Err(pre_err(error.into())),
    };
    if let Ok(metadata) = fs::metadata(path) {
        file.as_file()
            .set_permissions(metadata.permissions())
            .map_err(|err| pre_err(err.into()))?;
    }
    file.write_all(bytes).map_err(|err| pre_err(err.into()))?;
    file.as_file()
        .sync_all()
        .map_err(|err| pre_err(err.into()))?;
    file.persist(path)
        .with_context(|| format!("replace {}", path.display()))
        .map_err(pre_err)?;
    // Only reached AFTER `persist(path)` has atomically replaced the target path.
    #[cfg(test)]
    if let Some(err) = take_post_persist_sync_fault(path) {
        return Err(post_err(err));
    }
    File::open(parent)
        .and_then(|dir| dir.sync_all())
        .map_err(|err| post_err(err.into()))?;
    Ok(())
}

pub(crate) enum PreparedAtomicWrite {
    TempFile {
        parent: PathBuf,
        file: NamedTempFile,
    },
    #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
    SelectedFileFallback { bytes: Vec<u8> },
}

struct BackupFileGuard {
    path: PathBuf,
    armed: bool,
}

impl BackupFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for BackupFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn file_changed_err(message: impl Into<String>) -> AtomicWriteError {
    AtomicWriteError {
        replaced: false,
        source: crate::protocol::SessionRefusal {
            cause: Some(crate::protocol::ErrorCause::FileChanged),
            code: "changed".into(),
            message: message.into(),
        }
        .into(),
    }
}

fn hard_link_backup(
    dest: &Path,
    parent: &Path,
) -> std::result::Result<BackupFileGuard, AtomicWriteError> {
    for _ in 0..8 {
        let candidate = parent.join(format!(".tb-backup-{}", uuid::Uuid::new_v4().simple()));
        match fs::hard_link(dest, &candidate) {
            Ok(()) => return Ok(BackupFileGuard::new(candidate)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Err(file_changed_err(
                    "local notebook was removed on disk; save a copy or reopen before pulling from Google Drive",
                ));
            }
            Err(error) => {
                return Err(AtomicWriteError {
                    replaced: false,
                    source: anyhow::Error::from(error).context(format!(
                        "create hard-link backup of {} before replacement",
                        dest.display()
                    )),
                });
            }
        }
    }
    Err(AtomicWriteError {
        replaced: false,
        source: anyhow::anyhow!(
            "could not allocate temporary backup name for {}",
            dest.display()
        ),
    })
}

impl PreparedAtomicWrite {
    /// Prepare, write, and `sync_all()` a replacement temporary file BEFORE acquiring the final
    /// manifest lock and running destination state verification.
    pub(crate) fn prepare(path: &Path, bytes: &[u8]) -> Result<Self> {
        let parent = path.parent().context("path needs a parent")?.to_path_buf();
        let mut file = match NamedTempFile::new_in(&parent) {
            Ok(file) => file,
            #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
            Err(error) if error.kind() == ErrorKind::PermissionDenied => {
                #[cfg(test)]
                run_during_prepare_atomic_write_hook(path);
                return Ok(Self::SelectedFileFallback {
                    bytes: bytes.to_vec(),
                });
            }
            Err(error) => return Err(error.into()),
        };
        if let Ok(metadata) = fs::metadata(path) {
            file.as_file().set_permissions(metadata.permissions())?;
        }
        file.write_all(bytes)?;
        #[cfg(test)]
        run_during_prepare_atomic_write_hook(path);
        file.as_file().sync_all()?;
        Ok(Self::TempFile { parent, file })
    }

    pub(crate) fn commit_unchecked(self, path: &Path) -> std::result::Result<(), AtomicWriteError> {
        let pre_err = |source: anyhow::Error| AtomicWriteError {
            replaced: false,
            source,
        };
        let post_err = |source: anyhow::Error| AtomicWriteError {
            replaced: true,
            source,
        };
        #[cfg(test)]
        if let Some(err) = take_pre_persist_write_fault(path) {
            return Err(pre_err(err));
        }
        match self {
            Self::TempFile { parent, file } => {
                if let Ok(metadata) = fs::metadata(path) {
                    let _ = file.as_file().set_permissions(metadata.permissions());
                }
                file.persist(path)
                    .with_context(|| format!("replace {}", path.display()))
                    .map_err(pre_err)?;
                #[cfg(test)]
                if let Some(err) = take_post_persist_sync_fault(path) {
                    return Err(post_err(err));
                }
                File::open(&parent)
                    .and_then(|dir| dir.sync_all())
                    .map_err(|err| post_err(err.into()))?;
                Ok(())
            }
            #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
            Self::SelectedFileFallback { bytes } => {
                replace_selected_file(path, &bytes).map_err(pre_err)
            }
        }
    }

    /// Commit exclusively to a destination that MUST still be absent, failing with `FileChanged`
    /// (never overwriting) if another process created `path` concurrently.
    pub(crate) fn commit_exclusive(self, path: &Path) -> std::result::Result<(), AtomicWriteError> {
        let pre_err = |source: anyhow::Error| AtomicWriteError {
            replaced: false,
            source,
        };
        let post_err = |source: anyhow::Error| AtomicWriteError {
            replaced: true,
            source,
        };
        #[cfg(test)]
        if let Some(err) = take_pre_persist_write_fault(path) {
            return Err(pre_err(err));
        }
        match self {
            Self::TempFile { parent, file } => {
                match fs::hard_link(file.path(), path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                        return Err(file_changed_err(
                            "local notebook was created on disk; save a copy or reopen before pulling from Google Drive",
                        ));
                    }
                    Err(error) => {
                        return Err(pre_err(
                            anyhow::Error::from(error)
                                .context(format!("create {}", path.display())),
                        ));
                    }
                }
                // `path` is now linked to the synced inode; any error from here is post-replace.
                let _ = file.close();
                #[cfg(test)]
                if let Some(err) = take_post_persist_sync_fault(path) {
                    return Err(post_err(err));
                }
                File::open(&parent)
                    .and_then(|dir| dir.sync_all())
                    .map_err(|err| post_err(err.into()))?;
                Ok(())
            }
            #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
            Self::SelectedFileFallback { bytes } => {
                let mut created = match OpenOptions::new().write(true).create_new(true).open(path) {
                    Ok(file) => file,
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                        return Err(file_changed_err(
                            "local notebook was created on disk; save a copy or reopen before pulling from Google Drive",
                        ));
                    }
                    Err(error) => return Err(pre_err(error.into())),
                };
                if let Err(error) = created.write_all(&bytes).and_then(|()| created.sync_all()) {
                    let _ = fs::remove_file(path);
                    return Err(pre_err(error.into()));
                }
                Ok(())
            }
        }
    }

    /// Atomically replace an existing file ONLY if its on-disk content still matches
    /// `expected_digest`. Hard-links the existing destination to a temporary backup before
    /// `rename` and verifies the backup digest both before and after `rename`, restoring
    /// displaced external bytes cleanly if an unlocked external writer raced the rename itself.
    pub(crate) fn commit_replacing_expected_digest(
        self,
        path: &Path,
        expected_digest: &str,
        expected_new_digest: &str,
    ) -> std::result::Result<(), AtomicWriteError> {
        let pre_err = |source: anyhow::Error| AtomicWriteError {
            replaced: false,
            source,
        };
        let post_err = |source: anyhow::Error| AtomicWriteError {
            replaced: true,
            source,
        };
        #[cfg(test)]
        if let Some(err) = take_pre_persist_write_fault(path) {
            return Err(pre_err(err));
        }
        match self {
            Self::TempFile { parent, file } => {
                let mut backup = hard_link_backup(path, &parent)?;
                let pre_bytes = fs::read(&backup.path)
                    .with_context(|| format!("verify backup of {}", path.display()))
                    .map_err(pre_err)?;
                if digest(&pre_bytes) != expected_digest {
                    return Err(file_changed_err(
                        "local notebook changed on disk; save a copy or reopen before pulling from Google Drive",
                    ));
                }
                if let Ok(metadata) = fs::metadata(&backup.path) {
                    let _ = file.as_file().set_permissions(metadata.permissions());
                }
                #[cfg(test)]
                run_post_backup_before_rename_hook(path);
                file.persist(path)
                    .with_context(|| format!("replace {}", path.display()))
                    .map_err(pre_err)?;
                let post_bytes = match fs::read(&backup.path) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        return Err(post_err(anyhow::Error::from(error).context(format!(
                            "verify displaced backup of {} after rename",
                            path.display()
                        ))));
                    }
                };
                if digest(&post_bytes) != expected_digest {
                    // An unlocked concurrent writer modified the displaced inode between the
                    // pre-rename digest check and `rename`! Restore the displaced inode if `path`
                    // still holds our pulled bytes so no external edit is ever lost.
                    let dest_is_ours = fs::read(path)
                        .map(|bytes| digest(&bytes) == expected_new_digest)
                        .unwrap_or(false);
                    if dest_is_ours {
                        match fs::rename(&backup.path, path) {
                            Ok(()) => {
                                backup.disarm();
                                let _ = File::open(&parent).and_then(|dir| dir.sync_all());
                                return Err(file_changed_err(
                                    "local notebook changed on disk during Google Drive pull; restored concurrent external changes",
                                ));
                            }
                            Err(restore_err) => {
                                backup.disarm();
                                return Err(post_err(anyhow::anyhow!(
                                    "local notebook changed concurrently during Google Drive pull and restoring displaced file failed ({restore_err}); external bytes preserved at {}",
                                    backup.path.display()
                                )));
                            }
                        }
                    }
                    // Another writer already replaced `path` again after our rename; preserve
                    // `backup.path` so displaced bytes are not lost either.
                    backup.disarm();
                    return Err(file_changed_err(format!(
                        "local notebook changed concurrently during Google Drive pull; displaced bytes preserved at {}",
                        backup.path.display()
                    )));
                }
                // Match confirmed: unlink backup before parent directory fsync.
                drop(backup);
                #[cfg(test)]
                if let Some(err) = take_post_persist_sync_fault(path) {
                    return Err(post_err(err));
                }
                File::open(&parent)
                    .and_then(|dir| dir.sync_all())
                    .map_err(|err| post_err(err.into()))?;
                Ok(())
            }
            #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
            Self::SelectedFileFallback { bytes } => {
                let disk_bytes = match fs::read(path) {
                    Ok(disk) => disk,
                    Err(error) if error.kind() == ErrorKind::NotFound => {
                        return Err(file_changed_err(
                            "local notebook was removed on disk; save a copy or reopen before pulling from Google Drive",
                        ));
                    }
                    Err(error) => return Err(pre_err(error.into())),
                };
                if digest(&disk_bytes) != expected_digest {
                    return Err(file_changed_err(
                        "local notebook changed on disk; save a copy or reopen before pulling from Google Drive",
                    ));
                }
                replace_selected_file(path, &bytes).map_err(pre_err)
            }
        }
    }
}

#[cfg(test)]
std::thread_local! {
    static PRE_PERSIST_WRITE_FAULT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    static POST_PERSIST_SYNC_FAULT: std::cell::RefCell<Option<(PathBuf, bool)>> = const { std::cell::RefCell::new(None) };
    #[allow(clippy::type_complexity)]
    static DURING_PREPARE_ATOMIC_WRITE_HOOK: std::cell::RefCell<Option<(PathBuf, Box<dyn FnOnce()>)>> =
        const { std::cell::RefCell::new(None) };
    #[allow(clippy::type_complexity)]
    static POST_BACKUP_BEFORE_RENAME_HOOK: std::cell::RefCell<Option<(PathBuf, Box<dyn FnOnce()>)>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_during_prepare_atomic_write_hook(path: PathBuf, hook: impl FnOnce() + 'static) {
    DURING_PREPARE_ATOMIC_WRITE_HOOK.with(|slot| {
        *slot.borrow_mut() = Some((path, Box::new(hook)));
    });
}

#[cfg(test)]
fn run_during_prepare_atomic_write_hook(path: &Path) {
    let hook = DURING_PREPARE_ATOMIC_WRITE_HOOK.with(|slot| {
        let matches = slot
            .borrow()
            .as_ref()
            .is_some_and(|(target, _)| target == path);
        if matches {
            slot.borrow_mut().take().map(|(_, hook)| hook)
        } else {
            None
        }
    });
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
pub(crate) fn set_post_backup_before_rename_hook(path: PathBuf, hook: impl FnOnce() + 'static) {
    POST_BACKUP_BEFORE_RENAME_HOOK.with(|slot| {
        *slot.borrow_mut() = Some((path, Box::new(hook)));
    });
}

#[cfg(test)]
fn run_post_backup_before_rename_hook(path: &Path) {
    let hook = POST_BACKUP_BEFORE_RENAME_HOOK.with(|slot| {
        let matches = slot
            .borrow()
            .as_ref()
            .is_some_and(|(target, _)| target == path);
        if matches {
            slot.borrow_mut().take().map(|(_, hook)| hook)
        } else {
            None
        }
    });
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
pub(crate) fn inject_pre_persist_write_fault(path: PathBuf) {
    PRE_PERSIST_WRITE_FAULT.with(|slot| {
        *slot.borrow_mut() = Some(path);
    });
}

#[cfg(test)]
fn take_pre_persist_write_fault(path: &Path) -> Option<anyhow::Error> {
    PRE_PERSIST_WRITE_FAULT.with(|slot| {
        let matches = slot.borrow().as_deref() == Some(path);
        if matches {
            slot.borrow_mut().take();
            Some(anyhow::anyhow!(
                "simulated pre-persist atomic write failure for {}",
                path.display()
            ))
        } else {
            None
        }
    })
}

#[cfg(test)]
pub(crate) fn inject_post_persist_sync_fault(path: PathBuf) {
    POST_PERSIST_SYNC_FAULT.with(|slot| {
        *slot.borrow_mut() = Some((path, false));
    });
}

#[cfg(test)]
pub(crate) fn inject_post_persist_sync_fault_then_pre_fault(path: PathBuf) {
    POST_PERSIST_SYNC_FAULT.with(|slot| {
        *slot.borrow_mut() = Some((path, true));
    });
}

#[cfg(test)]
fn take_post_persist_sync_fault(path: &Path) -> Option<anyhow::Error> {
    let arm_followup = POST_PERSIST_SYNC_FAULT.with(|slot| {
        let matches = slot
            .borrow()
            .as_ref()
            .is_some_and(|(target, _)| target == path);
        if matches {
            slot.borrow_mut().take().map(|(_, followup)| followup)
        } else {
            None
        }
    });
    if let Some(followup) = arm_followup {
        if followup {
            inject_pre_persist_write_fault(path.to_path_buf());
        }
        Some(anyhow::anyhow!(
            "simulated parent directory sync_all failure after atomic persist of {}",
            path.display()
        ))
    } else {
        None
    }
}

#[cfg(all(target_os = "macos", feature = "mac-app-store"))]
fn replace_selected_file(path: &Path, bytes: &[u8]) -> Result<()> {
    use objc2_foundation::{NSData, NSDataWritingOptions, NSURL};
    objc2::rc::autoreleasepool(|_| {
        let url = NSURL::from_file_path(path).context("invalid selected file URL")?;
        NSData::with_bytes(bytes)
            .writeToURL_options_error(&url, NSDataWritingOptions::Atomic)
            .map_err(|error| anyhow::anyhow!("replace {}: {error}", path.display()))
    })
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

pub(crate) fn lock_with_deadline(path: &Path, deadline: std::time::Instant) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(std::io::Error::new(
                        ErrorKind::TimedOut,
                        format!("timed out waiting for lock {}", path.display()),
                    )
                    .into());
                }
                std::thread::sleep(remaining.min(std::time::Duration::from_millis(10)));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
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
                    && metadata.uid() == unsafe { libc::geteuid() },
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

pub(crate) fn recovery_path_for_notebook_in(recovery_root: &Path, path: &Path) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    let key = digest(path.as_os_str().as_bytes());
    recovery_root.join(format!("{key}.json"))
}

pub(crate) fn recovery_path_for_notebook(path: &Path) -> Result<PathBuf> {
    Ok(recovery_path_for_notebook_in(&recovery_dir()?, path))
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

    #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
    #[test]
    fn replace_selected_notebook_preserves_other_files_and_reports_failure() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("Training loss – 10 epochs.tb");
        let other = dir.path().join("other.tb");
        fs::write(&file, b"old")?;
        fs::write(&other, b"other")?;
        replace_selected_file(&file, b"new")?;
        assert_eq!(fs::read(file)?, b"new");
        assert_eq!(fs::read(other)?, b"other");
        assert!(replace_selected_file(dir.path(), b"invalid").is_err());
        Ok(())
    }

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

    #[test]
    fn write_atomic_checked_distinguishes_pre_replace_and_post_replace_errors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("target.tb");
        fs::write(&file, b"original")?;

        // Pre-replace failure reports `replaced == false` and leaves original bytes untouched.
        inject_pre_persist_write_fault(file.clone());
        let pre = write_atomic_checked(&file, b"replacement").unwrap_err();
        assert!(!pre.replaced, "pre-persist failure must set replaced=false");
        assert_eq!(fs::read(&file)?, b"original");

        // Post-replace dir-fsync failure reports `replaced == true` and replacement is on disk.
        inject_post_persist_sync_fault(file.clone());
        let post = write_atomic_checked(&file, b"replacement").unwrap_err();
        assert!(
            post.replaced,
            "post-persist dir-fsync failure must set replaced=true"
        );
        assert_eq!(fs::read(&file)?, b"replacement");
        Ok(())
    }

    #[test]
    fn direct_ipynb_read_write_round_trip_preserves_sql_and_collapse_meta() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("Analysis.IPYNB");
        assert!(is_ipynb_path(&path));
        assert!(!is_ipynb_path(&dir.path().join("demo.tb")));

        let mut md = StoredCell::new_with_kind(CellKind::Markdown, "# Heading".into());
        md.id = "c-md".into();
        md.set_collapsed(true);

        let mut code = StoredCell::new_with_kind(CellKind::Code, "x = 42\nx".into());
        code.id = "c-code".into();
        code.set_output_collapsed(true);
        code.meta.insert("exec_count".into(), Value::from(2));
        code.outputs.push(Output {
            kind: "execute_result".into(),
            text: Some("42".into()),
            data: std::collections::BTreeMap::from([("text/plain".into(), "42".into())]),
            ..Default::default()
        });

        let mut sql = StoredCell::new_with_kind(CellKind::Sql, "SELECT 1 AS n".into());
        sql.id = "c-sql".into();
        sql.set_sql_connection(Some("warehouse".into()));
        sql.set_sql_into(Some("result_df".into()));
        sql.set_collapsed(true);
        sql.set_output_collapsed(true);

        let mut nb = Notebook {
            cells: vec![md, code, sql],
            ..Notebook::default()
        };
        let written_hash = write_notebook(&path, &mut nb)?;

        // Must be valid nbformat 4 JSON on disk.
        let raw: Value = serde_json::from_slice(&fs::read(&path)?)?;
        assert_eq!(raw["nbformat"], 4);
        assert_eq!(raw["cells"][2]["cell_type"], "code");

        // Transparent read_notebook converts back losslessly.
        let (loaded, read_hash) = read_notebook(&path)?;
        assert_eq!(read_hash, written_hash);
        assert_eq!(loaded.cells.len(), 3);
        assert_eq!(loaded.cells[0].kind, CellKind::Markdown);
        assert!(loaded.cells[0].collapsed());
        assert!(!loaded.cells[0].output_collapsed());

        assert_eq!(loaded.cells[1].kind, CellKind::Code);
        assert!(!loaded.cells[1].collapsed());
        assert!(loaded.cells[1].output_collapsed());
        assert_eq!(loaded.cells[1].exec_count(), Some(2));
        assert_eq!(loaded.cells[1].outputs[0].text.as_deref(), Some("42"));

        assert_eq!(loaded.cells[2].kind, CellKind::Sql);
        assert_eq!(
            loaded.cells[2].sql_connection().as_deref(),
            Some("warehouse")
        );
        assert_eq!(loaded.cells[2].sql_into().as_deref(), Some("result_df"));
        assert!(loaded.cells[2].collapsed());
        assert!(loaded.cells[2].output_collapsed());
        Ok(())
    }

    #[test]
    fn tb_round_trip_preserves_sql_kind_meta_and_collapsed_flags() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("queries.tb");
        let mut sql = StoredCell::new_with_kind(CellKind::Sql, "SELECT * FROM events".into());
        sql.id = "sql-1".into();
        sql.set_sql_connection(Some("prod_ro".into()));
        sql.set_sql_into(Some("events_df".into()));
        sql.set_collapsed(true);
        sql.set_output_collapsed(true);

        let mut nb = Notebook {
            cells: vec![sql],
            ..Notebook::default()
        };
        write_notebook(&path, &mut nb)?;
        let (loaded, _) = read_notebook(&path)?;
        let cell = &loaded.cells[0];
        assert_eq!(cell.kind, CellKind::Sql);
        assert_eq!(cell.sql_connection().as_deref(), Some("prod_ro"));
        assert_eq!(cell.sql_into().as_deref(), Some("events_df"));
        assert!(cell.collapsed());
        assert!(cell.output_collapsed());

        let view = cell.view(1, None, false);
        assert_eq!(view.kind, CellKind::Sql);
        assert_eq!(view.sql_connection.as_deref(), Some("prod_ro"));
        assert_eq!(view.sql_into.as_deref(), Some("events_df"));
        assert!(view.collapsed);
        assert!(view.output_collapsed);
        Ok(())
    }
}
