use super::{AgentThread, TurnRecord, TurnStatus};
use crate::preferences::{self, AdapterConfig};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

#[derive(Clone)]
pub struct ThreadStore {
    pub(super) project: PathBuf,
    pub(super) dir: PathBuf,
}

pub(super) fn now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

impl ThreadStore {
    pub fn open(project: &Path) -> Result<Self> {
        Self::at(project, &preferences::data_dir()?)
    }

    pub(crate) fn at(project: &Path, data: &Path) -> Result<Self> {
        let project = project
            .canonicalize()
            .context("resolve the agent project folder")?;
        ensure!(project.is_dir(), "The project must be a folder.");
        let key = Sha256::digest(project.as_os_str().as_encoded_bytes());
        let dir = data.join("threads").join(format!("{key:x}"));
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        let metadata = fs::symlink_metadata(&dir)?;
        ensure!(
            metadata.is_dir() && metadata.mode() & 0o077 == 0,
            "The thread folder must be private."
        );
        Ok(Self { project, dir })
    }

    pub fn create(&self, title: &str, agent: AdapterConfig) -> Result<AgentThread> {
        ensure!(!title.trim().is_empty(), "Enter a thread title.");
        let record = AgentThread::empty(Uuid::new_v4().to_string(), title.trim(), agent);
        self.save(&record)?;
        Ok(record)
    }

    pub fn list(&self) -> Result<Vec<AgentThread>> {
        let mut rows = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "json") {
                let id = path
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .context("invalid thread filename")?;
                rows.push(self.read(id)?);
            }
        }
        rows.sort_by(|a, b| b.updated.cmp(&a.updated).then_with(|| a.id.cmp(&b.id)));
        Ok(rows)
    }

    pub(super) fn lease(&self, id: &str) -> Result<File> {
        Uuid::parse_str(id).context("invalid local thread ID")?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.dir.join(format!("{id}.lock")))?;
        Ok(file)
    }

    fn raw(&self, id: &str) -> Result<AgentThread> {
        Uuid::parse_str(id).context("invalid local thread ID")?;
        Ok(serde_json::from_slice(&fs::read(
            self.dir.join(format!("{id}.json")),
        )?)?)
    }

    pub(crate) fn read(&self, id: &str) -> Result<AgentThread> {
        let row = self.raw(id)?;
        if row.turns.last().is_some_and(TurnRecord::running) {
            let lease = self.lease(id)?;
            match lease.try_lock() {
                Ok(()) => return self.read_locked(id),
                Err(fs::TryLockError::WouldBlock) => {}
                Err(fs::TryLockError::Error(error)) => return Err(error.into()),
            }
        }
        Ok(row)
    }

    pub(super) fn read_locked(&self, id: &str) -> Result<AgentThread> {
        let mut row = self.raw(id)?;
        if let Some(turn) = row.turns.last_mut().filter(|turn| turn.running()) {
            if let Some(scope) = turn.scope.take() {
                super::disable_scope(&scope)?;
                for link in super::take_receipts(&scope, &turn.id)? {
                    if !turn.links.contains(&link) {
                        turn.links.push(link);
                    }
                }
            }
            turn.status = TurnStatus::Failed(
                "The app closed before the agent finished. The prompt was not resent.".into(),
            );
            self.save(&row)?;
        }
        Ok(row)
    }

    pub(super) fn save(&self, row: &AgentThread) -> Result<()> {
        turbobook::write_atomic(
            &self.dir.join(format!("{}.json", row.id)),
            &serde_json::to_vec(row)?,
        )
    }
}

pub(super) fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}
