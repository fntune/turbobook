//! Private crash recovery. One atomic base record followed by synced JSON lines.
use crate::{
    history::{JournalEdit, StoredEdit},
    protocol::{CellKind, Draft, Output},
    storage::{self, Notebook, Recovery, StoredCell},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, ErrorKind, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

const PREFIX: &[u8] = b"Turbobook recovery 1\n";
const COMPACT_RECORDS: usize = 512;
const COMPACT_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Base {
    File {
        path: Option<PathBuf>,
        hash: Option<String>,
    },
    Checkpoint {
        state: Box<Recovery>,
        owners: Vec<String>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Entry {
    Draft {
        actor: String,
        value: Option<Draft>,
        claimed: Option<usize>,
    },
    Insert {
        #[serde(default)]
        history: Option<JournalEdit>,
        index: usize,
        cell: StoredCell,
    },
    Edit {
        #[serde(default)]
        history: Option<JournalEdit>,
        id: String,
        source: String,
        revision: u64,
    },
    Delete {
        #[serde(default)]
        history: Option<JournalEdit>,
        id: String,
    },
    ClearOutputs {
        cell: Option<String>,
    },
    Move {
        id: String,
        index: usize,
    },
    SetKind {
        id: String,
        kind: CellKind,
        revision: u64,
    },
    SetMeta {
        id: String,
        meta: Map<String, Value>,
    },
    Start {
        run: String,
    },
    Finish {
        result: Option<CellResult>,
        unknown: Option<String>,
    },
}

#[derive(Serialize, Deserialize)]
pub(crate) struct CellResult {
    pub id: String,
    pub outputs: Vec<Output>,
    pub meta: Map<String, Value>,
}

#[derive(Default)]
pub(crate) struct Journal {
    committed: u64,
    added: u64,
    records: usize,
}

impl Journal {
    pub(crate) fn compact_due(&self) -> bool {
        self.records >= COMPACT_RECORDS || self.added >= COMPACT_BYTES
    }

    pub(crate) fn clear(&mut self, path: &Path) -> Result<()> {
        match fs::remove_file(path) {
            Ok(()) => {
                File::open(path.parent().context("missing recovery directory")?)?.sync_all()?
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        *self = Self::default();
        Ok(())
    }

    pub(crate) fn checkpoint(
        &mut self,
        path: &Path,
        state: Recovery,
        owners: Vec<String>,
    ) -> Result<()> {
        self.replace(
            path,
            Base::Checkpoint {
                state: Box::new(state),
                owners,
            },
            None,
        )
    }

    fn replace(&mut self, path: &Path, base: Base, entry: Option<&Entry>) -> Result<()> {
        let mut bytes = PREFIX.to_vec();
        serde_json::to_writer(&mut bytes, &base)?;
        bytes.push(b'\n');
        if let Some(entry) = entry {
            serde_json::to_writer(&mut bytes, entry)?;
            bytes.push(b'\n');
        }
        storage::write_atomic(path, &bytes)?;
        *self = Self {
            committed: bytes.len() as u64,
            ..Self::default()
        };
        Ok(())
    }

    pub(crate) fn append(
        &mut self,
        path: &Path,
        book: Option<PathBuf>,
        hash: Option<String>,
        entry: Entry,
    ) -> Result<()> {
        if self.committed == 0 {
            return self.replace(path, Base::File { path: book, hash }, Some(&entry));
        }
        let mut bytes = serde_json::to_vec(&entry)?;
        bytes.push(b'\n');
        let mut file = OpenOptions::new().write(true).open(path)?;
        // A failed write can leave a tail in the running process. Retry at the last durable offset.
        let length = file.metadata()?.len();
        ensure!(
            length >= self.committed,
            "recovery log shortened unexpectedly"
        );
        if length != self.committed {
            file.set_len(self.committed)?;
        }
        file.seek(SeekFrom::Start(self.committed))?;
        if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_data()) {
            file.set_len(self.committed)
                .context("roll back failed recovery write")?;
            file.sync_data()?;
            return Err(error.into());
        }
        self.committed += bytes.len() as u64;
        self.added += bytes.len() as u64;
        self.records += 1;
        Ok(())
    }
}

pub(crate) fn read(
    path: &Path,
    notebook: &Notebook,
    disk_hash: Option<&str>,
    saved_edits: &[StoredEdit],
) -> Result<Option<Recovery>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut reader = BufReader::new(file);
    if !reader.fill_buf()?.starts_with(PREFIX) {
        return Ok(Some(
            serde_json::from_reader(reader).context("read legacy or staged recovery")?,
        ));
    }
    reader.consume(PREFIX.len());
    let mut line = Vec::new();
    reader.read_until(b'\n', &mut line)?;
    ensure!(line.last() == Some(&b'\n'), "incomplete recovery base");
    let mut owned = BTreeMap::new();
    let mut base_changed = false;
    let mut state = match serde_json::from_slice::<Base>(&line)? {
        Base::File { path, hash } => {
            let mut state = Recovery {
                path,
                base_hash: hash,
                next_hash: None,
                notebook: Notebook::default(),
                edits: Vec::new(),
                revisions: Default::default(),
                drafts: Vec::new(),
                active: None,
                unknown_runs: Vec::new(),
            };
            base_changed = disk_hash != state.base_hash.as_deref();
            if !base_changed {
                state.notebook = notebook.clone();
                state.edits = saved_edits.to_vec();
            }
            state
        }
        Base::Checkpoint { state, owners } => {
            let mut state = *state;
            ensure!(
                owners.len() <= state.drafts.len(),
                "invalid recovery draft owners"
            );
            let drafts = state.drafts.drain(..owners.len());
            owned.extend(owners.into_iter().zip(drafts));
            state
        }
    };
    loop {
        line.clear();
        reader.read_until(b'\n', &mut line)?;
        if line.last() != Some(&b'\n') {
            break; // The final append had not completed when the session stopped.
        }
        let entry: Entry =
            serde_json::from_slice(&line).context("invalid complete recovery entry")?;
        // A staged save describes the file before any appended records. A later edit
        // must survive restart even when the saved file already has the staged hash.
        if let Some(saved) = state.next_hash.take()
            && disk_hash == Some(saved.as_str())
        {
            state.base_hash = Some(saved);
        }
        match entry {
            // Execution intent still matters when an external edit prevents notebook restoration.
            Entry::Insert { .. }
            | Entry::Edit { .. }
            | Entry::Delete { .. }
            | Entry::ClearOutputs { .. }
            | Entry::Move { .. }
            | Entry::SetKind { .. }
            | Entry::SetMeta { .. }
                if base_changed => {}
            Entry::Draft {
                actor,
                value,
                claimed,
            } => {
                if let Some(index) = claimed {
                    ensure!(index < state.drafts.len(), "invalid recovered draft index");
                    state.drafts.remove(index);
                }
                if let Some(draft) = value {
                    owned.insert(actor, draft);
                } else {
                    owned.remove(&actor);
                }
            }
            Entry::Insert {
                index,
                cell,
                history,
            } => {
                ensure!(
                    index <= state.notebook.cells.len(),
                    "invalid recovery insertion"
                );
                state
                    .revisions
                    .insert(cell.id.clone(), cell.source_revision());
                state
                    .edits
                    .extend(history.map(|entry| entry.with_sources(None, Some(&cell.source))));
                state.notebook.cells.insert(index, cell);
            }
            Entry::Edit {
                id,
                source,
                revision,
                history,
            } => {
                let cell = state
                    .notebook
                    .cells
                    .iter_mut()
                    .find(|cell| cell.id == id)
                    .context("unknown recovery cell")?;
                state.edits.extend(
                    history.map(|entry| entry.with_sources(Some(&cell.source), Some(&source))),
                );
                cell.source = source;
                cell.set_source_revision(revision);
                state.revisions.insert(id, revision);
            }
            Entry::Delete { id, history } => {
                let index = state
                    .notebook
                    .cells
                    .iter()
                    .position(|cell| cell.id == id)
                    .context("unknown deleted cell")?;
                let cell = state.notebook.cells.remove(index);
                state
                    .edits
                    .extend(history.map(|entry| entry.with_sources(Some(&cell.source), None)));
                state.revisions.remove(&id);
            }
            Entry::ClearOutputs { cell } => {
                if let Some(id) = cell {
                    let target = state
                        .notebook
                        .cells
                        .iter_mut()
                        .find(|cell| cell.id == id)
                        .context("unknown cleared cell")?;
                    target.clear_result();
                } else {
                    for target in &mut state.notebook.cells {
                        target.clear_result();
                    }
                }
            }
            Entry::Move { id, index } => {
                let current = state
                    .notebook
                    .cells
                    .iter()
                    .position(|cell| cell.id == id)
                    .context("unknown moved cell")?;
                ensure!(
                    index < state.notebook.cells.len(),
                    "invalid recovery cell move"
                );
                let cell = state.notebook.cells.remove(current);
                state.notebook.cells.insert(index, cell);
            }
            Entry::SetKind { id, kind, revision } => {
                let cell = state
                    .notebook
                    .cells
                    .iter_mut()
                    .find(|cell| cell.id == id)
                    .context("unknown cell for type change")?;
                cell.kind = kind;
                if kind == CellKind::Markdown {
                    cell.clear_result();
                }
                cell.set_source_revision(revision);
                state.revisions.insert(id, revision);
            }
            Entry::SetMeta { id, meta } => {
                let cell = state
                    .notebook
                    .cells
                    .iter_mut()
                    .find(|cell| cell.id == id)
                    .context("unknown cell for metadata update")?;
                cell.meta = meta;
                state.revisions.insert(id, cell.source_revision());
            }
            Entry::Start { run } => state.active = Some(run),
            Entry::Finish { result, unknown } => {
                if let Some(id) = unknown {
                    state.unknown_runs.push(id);
                }
                if !base_changed && let Some(result) = result {
                    let cell = state
                        .notebook
                        .cells
                        .iter_mut()
                        .find(|cell| cell.id == result.id)
                        .context("unknown result cell")?;
                    cell.outputs = result.outputs;
                    cell.meta = result.meta;
                }
                state.active = None;
            }
        }
    }
    state.drafts.splice(0..0, owned.into_values());
    Ok(Some(state))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_later_edit_survives_a_completed_staged_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recovery");
        let cell = StoredCell::new("1".into());
        let id = cell.id.clone();
        let notebook = Notebook {
            cells: vec![cell],
            ..Notebook::default()
        };
        let saved = Recovery {
            path: None,
            base_hash: Some("old".into()),
            next_hash: Some("saved".into()),
            notebook: notebook.clone(),
            edits: Vec::new(),
            revisions: Default::default(),
            drafts: vec![],
            active: None,
            unknown_runs: vec![],
        };
        let mut journal = Journal::default();
        journal.checkpoint(&path, saved, vec![]).unwrap();
        journal
            .append(
                &path,
                None,
                None,
                Entry::Edit {
                    id,
                    source: "2".into(),
                    revision: 2,
                    history: None,
                },
            )
            .unwrap();
        let restored = read(&path, &notebook, Some("saved"), &[]).unwrap().unwrap();
        assert_eq!(restored.base_hash.as_deref(), Some("saved"));
        assert!(restored.next_hash.is_none());
        assert_eq!(restored.notebook.cells[0].source, "2");
    }
}
