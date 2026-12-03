//! Private source history. The saved notebook contains current cells only.
use crate::{
    protocol::{EditDetail, EditRef},
    storage,
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct RequestKey {
    pub id: String,
    pub input_hash: String,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct StoredEdit {
    pub detail: EditDetail,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<RequestKey>,
}

// Recovery entries already contain the changed source. Recover historical text from
// the cell immediately before and after applying that entry.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct JournalEdit {
    pub change: EditRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<RequestKey>,
}

impl JournalEdit {
    pub fn with_sources(self, before: Option<&str>, after: Option<&str>) -> StoredEdit {
        StoredEdit {
            request: self.request,
            detail: EditDetail {
                change: self.change,
                before: before.map(str::to_owned),
                after: after.map(str::to_owned),
            },
        }
    }
}

// The file hash selects the history committed with this exact save after a crash.
pub(crate) fn saved_path(path: &Path, hash: &str) -> Result<PathBuf> {
    let state = storage::state_dir()?;
    std::fs::create_dir_all(&state)?;
    let dir = state.join("edits");
    storage::private_dir(&dir)?;
    let key = storage::digest(path.as_os_str().as_encoded_bytes());
    Ok(dir.join(format!("{key}.{hash}.json")))
}

pub(crate) fn read(path: Option<&Path>, hash: Option<&str>) -> Result<Vec<StoredEdit>> {
    match (path, hash) {
        (Some(path), Some(hash)) => {
            Ok(storage::read_optional(&saved_path(path, hash)?)?.unwrap_or_default())
        }
        _ => Ok(Vec::new()),
    }
}

pub(crate) struct History {
    pub records: Vec<StoredEdit>,
    positions: HashMap<String, usize>,
    requests: HashMap<String, usize>,
    cells: HashMap<String, Vec<usize>>,
}

impl From<Vec<StoredEdit>> for History {
    fn from(records: Vec<StoredEdit>) -> Self {
        let mut history = Self {
            records: Vec::with_capacity(records.len()),
            positions: HashMap::new(),
            requests: HashMap::new(),
            cells: HashMap::new(),
        };
        for record in records {
            history.push(record);
        }
        history
    }
}

impl History {
    pub fn get(&self, id: &str) -> Option<&StoredEdit> {
        self.positions.get(id).map(|&index| &self.records[index])
    }

    pub fn request(&self, key: &str) -> Option<&StoredEdit> {
        self.requests.get(key).map(|&index| &self.records[index])
    }

    pub fn latest(&self, cell: &str) -> Option<&EditRef> {
        self.cells
            .get(cell)?
            .last()
            .map(|&index| &self.records[index].detail.change)
    }

    pub fn page(
        &self,
        cell: Option<&str>,
        before: Option<&str>,
        limit: usize,
    ) -> Option<Vec<EditRef>> {
        let end = match before {
            Some(id) => *self.positions.get(id)?,
            None => self.records.len(),
        };
        if let Some(cell) = cell {
            let indices = self.cells.get(cell).map(Vec::as_slice).unwrap_or_default();
            let page_end = indices.partition_point(|&index| index < end);
            return Some(
                indices[..page_end]
                    .iter()
                    .rev()
                    .take(limit)
                    .map(|&index| self.records[index].detail.change.clone())
                    .collect(),
            );
        }
        Some(
            self.records[..end]
                .iter()
                .rev()
                .take(limit)
                .map(|entry| entry.detail.change.clone())
                .collect(),
        )
    }

    pub fn push(&mut self, entry: StoredEdit) {
        self.positions
            .insert(entry.detail.change.id.clone(), self.records.len());
        if let Some(request) = &entry.request {
            self.requests.insert(request.id.clone(), self.records.len());
        }
        self.cells
            .entry(entry.detail.change.cell.clone())
            .or_default()
            .push(self.records.len());
        self.records.push(entry);
    }

    pub fn rollback(&mut self) {
        let entry = self.records.pop().expect("pending edit");
        self.positions.remove(&entry.detail.change.id);
        let cell = &entry.detail.change.cell;
        let indices = self.cells.get_mut(cell).expect("indexed edit");
        indices.pop();
        if indices.is_empty() {
            self.cells.remove(cell);
        }
        if let Some(request) = entry.request {
            self.requests.remove(&request.id);
        }
    }
}
