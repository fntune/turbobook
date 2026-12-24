use crate::{
    client,
    protocol::{ExperimentEvidence, ExperimentRef, Run},
    storage::{self, Notebook},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    cell::OnceCell,
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

// Three receipts at this limit fit in a session reply.
const MAX_RECEIPT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct NotebookIdentity {
    notebook: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    notebook_history_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    notebook_hash: Option<String>,
}

impl NotebookIdentity {
    pub(super) fn new(path: &Path, notebook: &Notebook, hash: Option<&str>) -> Option<Self> {
        let notebook_history_id = super::executions::history_id(notebook).map(str::to_owned);
        let notebook_hash = if notebook_history_id.is_some() {
            None
        } else {
            Some(hash?.to_owned())
        };
        Some(Self {
            notebook: path.to_owned(),
            notebook_history_id,
            notebook_hash,
        })
    }

    fn matches(&self, saved: &Self, first_saved_hash: Option<&str>) -> bool {
        self.notebook == saved.notebook
            && match &saved.notebook_history_id {
                Some(id) => self.notebook_history_id.as_ref() == Some(id),
                None => saved.notebook_hash.as_deref().is_some_and(|hash| {
                    self.notebook_hash.as_deref() == Some(hash) || first_saved_hash == Some(hash)
                }),
            }
    }
}

#[derive(Deserialize)]
struct Receipt {
    #[serde(flatten)]
    notebook: NotebookIdentity,
    #[serde(flatten)]
    evidence: ExperimentEvidence,
}

#[derive(Serialize)]
struct ReceiptToSave<'a> {
    #[serde(flatten)]
    notebook: &'a NotebookIdentity,
    session: &'a str,
    run: &'a Run,
}

pub(super) struct Queued {
    pub exploration: String,
    pub notebook: Option<NotebookIdentity>,
}

pub(super) struct History<'a> {
    root: PathBuf,
    directory: PathBuf,
    notebook: &'a NotebookIdentity,
    first_saved_hash: OnceCell<Option<String>>,
}

impl<'a> History<'a> {
    pub(super) fn new(state: &Path, notebook: &'a NotebookIdentity) -> Self {
        let root = state.join("experiments");
        let key = storage::digest(notebook.notebook.as_os_str().as_encoded_bytes());
        let directory = root.join(key);
        Self {
            root,
            directory,
            notebook,
            first_saved_hash: OnceCell::new(),
        }
    }

    pub(super) fn save(&self, session: &str, run: &Run) -> Result<()> {
        let receipt = ReceiptToSave {
            notebook: self.notebook,
            session,
            run,
        };
        let bytes = client::encode_with_limit(&receipt, MAX_RECEIPT_BYTES)
            .context("encode experiment receipt within the 16 MiB limit")?;
        self.create_directories()?;
        storage::write_atomic(&self.path(&run.id), &bytes)
    }

    pub(super) fn record_first_save(&self, source_hash: &str) -> Result<()> {
        let path = self
            .first_saved_path()
            .context("first save has no history ID")?;
        self.create_directories()?;
        storage::write_atomic(&path, source_hash.as_bytes())
    }

    fn first_saved_path(&self) -> Option<PathBuf> {
        let id = self.notebook.notebook_history_id.as_deref()?;
        Some(self.directory.join(format!("{id}.origin")))
    }

    fn first_saved_hash(&self) -> Result<Option<String>> {
        let Some(path) = self.first_saved_path() else {
            return Ok(None);
        };
        let Some(file) = private_file(&path)? else {
            return Ok(None);
        };
        let mut hash = String::new();
        file.take(65).read_to_string(&mut hash)?;
        ensure!(
            hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "invalid first-save notebook hash"
        );
        Ok(Some(hash))
    }

    fn create_directories(&self) -> Result<()> {
        fs::create_dir_all(self.root.parent().expect("profile directory"))?;
        storage::private_dir(&self.root)?;
        storage::private_dir(&self.directory)
    }

    pub(super) fn read(&self, reference: &ExperimentRef) -> Result<Option<ExperimentEvidence>> {
        let Some(file) = private_file(&self.path(&reference.id))? else {
            return Ok(None);
        };
        let receipt = read(file)?;
        let run = &receipt.evidence.run;
        if receipt.evidence.session != reference.session
            || run.id != reference.id
            || run.actor != reference.actor
            || run.cell.is_some()
            || run.revision.is_some()
            || run.outcome.is_none()
        {
            return Ok(None);
        }
        let first_saved_hash = if receipt.notebook.notebook_hash.is_some()
            && self.notebook.notebook_history_id.is_some()
        {
            self.first_saved_hash
                .get_or_init(|| match self.first_saved_hash() {
                    Ok(hash) => hash,
                    Err(error) => {
                        eprintln!("Turbobook experiment history first save: {error:#}");
                        None
                    }
                })
                .as_deref()
        } else {
            None
        };
        Ok(self
            .notebook
            .matches(&receipt.notebook, first_saved_hash)
            .then_some(receipt.evidence))
    }

    fn path(&self, id: &str) -> PathBuf {
        self.directory.join(format!("{id}.json"))
    }
}

fn private_file(path: &Path) -> Result<Option<File>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.mode() & 0o077 == 0
            && metadata.uid() == unsafe { libc::getuid() },
        "experiment history file must be private"
    );
    Ok(Some(file))
}

fn read(file: File) -> Result<Receipt> {
    let mut bytes = Vec::new();
    file.take((MAX_RECEIPT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_RECEIPT_BYTES,
        "experiment receipt exceeds 16 MiB"
    );
    let receipt = serde_json::from_slice(&bytes).context("parse experiment receipt")?;
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Outcome;

    #[test]
    fn receipt_without_history_id_matches_only_the_original_saved_file() {
        let state = tempfile::tempdir().unwrap();
        let path = state.path().join("file.tb");
        let notebook = Notebook::default();
        let original = storage::digest(b"original notebook");
        let changed = storage::digest(b"changed notebook");
        let by_hash = NotebookIdentity::new(&path, &notebook, Some(&original)).unwrap();
        let store = History::new(state.path(), &by_hash);

        let reference = ExperimentRef {
            id: super::super::new_id(),
            session: super::super::new_id(),
            actor: "agent:test@codex".into(),
        };
        let run = Run {
            id: reference.id.clone(),
            cell: None,
            revision: None,
            source: "1 + 1".into(),
            actor: reference.actor.clone(),
            started: true,
            outcome: Some(Outcome::Succeeded),
            outputs: Vec::new(),
            duration_ms: Some(7),
        };
        store.save(&reference.session, &run).unwrap();
        assert_eq!(store.read(&reference).unwrap().unwrap().run, run);

        let replacement = NotebookIdentity::new(&path, &notebook, Some(&changed)).unwrap();
        assert!(
            History::new(state.path(), &replacement)
                .read(&reference)
                .unwrap()
                .is_none()
        );
        assert!(NotebookIdentity::new(&path, &notebook, None).is_none());
    }
}
