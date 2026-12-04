//! Private source history. The saved notebook contains current cells only.
use crate::{
    protocol::{EditDetail, EditRef},
    storage,
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
};

const MAX_EDITS: usize = 2000;
const MAX_EDIT_BYTES: usize = 16 * 1024 * 1024;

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

fn edit_bytes(entry: &StoredEdit) -> usize {
    let detail = &entry.detail;
    detail.change.id.len()
        + detail.change.cell.len()
        + detail.change.actor.id.len()
        + detail.before.as_ref().map_or(0, String::len)
        + detail.after.as_ref().map_or(0, String::len)
        + entry
            .request
            .as_ref()
            .map_or(0, |request| request.id.len() + request.input_hash.len())
        + 128
}

pub(crate) struct History {
    pub records: VecDeque<StoredEdit>,
    base_offset: usize,
    bytes: usize,
    positions: HashMap<String, usize>,
    requests: HashMap<String, usize>,
    cells: HashMap<String, VecDeque<usize>>,
}

impl From<Vec<StoredEdit>> for History {
    fn from(records: Vec<StoredEdit>) -> Self {
        let mut history = Self {
            records: VecDeque::with_capacity(records.len().min(MAX_EDITS)),
            base_offset: 0,
            bytes: 0,
            positions: HashMap::new(),
            requests: HashMap::new(),
            cells: HashMap::new(),
        };
        for record in records {
            history.push(record);
        }
        history.prune();
        history
    }
}

impl History {
    pub fn get(&self, id: &str) -> Option<&StoredEdit> {
        let index = *self.positions.get(id)?;
        index
            .checked_sub(self.base_offset)
            .and_then(|offset| self.records.get(offset))
    }

    pub fn request(&self, key: &str) -> Option<&StoredEdit> {
        let index = *self.requests.get(key)?;
        index
            .checked_sub(self.base_offset)
            .and_then(|offset| self.records.get(offset))
    }

    pub fn latest(&self, cell: &str) -> Option<&EditRef> {
        let index = *self.cells.get(cell)?.back()?;
        index
            .checked_sub(self.base_offset)
            .and_then(|offset| self.records.get(offset))
            .map(|entry| &entry.detail.change)
    }

    pub fn page(
        &self,
        cell: Option<&str>,
        before: Option<&str>,
        limit: usize,
    ) -> Option<Vec<EditRef>> {
        let end = match before {
            Some(id) => *self.positions.get(id)?,
            None => self.base_offset + self.records.len(),
        };
        if let Some(cell) = cell {
            let Some(indices) = self.cells.get(cell) else {
                return Some(Vec::new());
            };
            let page_end = indices.partition_point(|&index| index < end);
            return Some(
                indices
                    .range(..page_end)
                    .rev()
                    .take(limit)
                    .map(|&index| self.records[index - self.base_offset].detail.change.clone())
                    .collect(),
            );
        }
        let relative_end = end.saturating_sub(self.base_offset);
        Some(
            self.records
                .range(..relative_end)
                .rev()
                .take(limit)
                .map(|entry| entry.detail.change.clone())
                .collect(),
        )
    }

    pub fn push(&mut self, entry: StoredEdit) {
        let index = self.base_offset + self.records.len();
        self.bytes += edit_bytes(&entry);
        self.positions.insert(entry.detail.change.id.clone(), index);
        if let Some(request) = &entry.request {
            self.requests.insert(request.id.clone(), index);
        }
        self.cells
            .entry(entry.detail.change.cell.clone())
            .or_default()
            .push_back(index);
        self.records.push_back(entry);
    }

    pub fn prune(&mut self) {
        self.prune_to(MAX_EDITS, MAX_EDIT_BYTES);
    }

    pub(crate) fn prune_to(&mut self, max_edits: usize, max_bytes: usize) {
        while self.records.len() > max_edits || (self.records.len() > 1 && self.bytes > max_bytes) {
            let evicted = self.base_offset;
            let entry = self.records.pop_front().expect("records non-empty");
            self.base_offset += 1;
            self.bytes -= edit_bytes(&entry);
            if self.positions.get(&entry.detail.change.id) == Some(&evicted) {
                self.positions.remove(&entry.detail.change.id);
            }
            if let Some(indices) = self.cells.get_mut(&entry.detail.change.cell) {
                if indices.front() == Some(&evicted) {
                    indices.pop_front();
                }
                if indices.is_empty() {
                    self.cells.remove(&entry.detail.change.cell);
                }
            }
            if let Some(request) = entry.request
                && self.requests.get(&request.id) == Some(&evicted)
            {
                self.requests.remove(&request.id);
            }
        }
    }

    pub fn rollback(&mut self) {
        let entry = self.records.pop_back().expect("pending edit");
        let index = self.base_offset + self.records.len();
        self.bytes -= edit_bytes(&entry);
        if self.positions.get(&entry.detail.change.id) == Some(&index) {
            self.positions.remove(&entry.detail.change.id);
        }
        let cell = &entry.detail.change.cell;
        let indices = self.cells.get_mut(cell).expect("indexed edit");
        let popped = indices.pop_back();
        debug_assert_eq!(popped, Some(index));
        if indices.is_empty() {
            self.cells.remove(cell);
        }
        if let Some(request) = entry.request
            && self.requests.get(&request.id) == Some(&index)
        {
            self.requests.remove(&request.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Actor, ActorKind, EditKind};

    fn sample(id: &str, cell: &str, req: &str, body: &str) -> StoredEdit {
        StoredEdit {
            detail: EditDetail {
                change: EditRef {
                    id: id.into(),
                    cell: cell.into(),
                    actor: Actor {
                        id: "cli".into(),
                        kind: ActorKind::Cli,
                    },
                    kind: EditKind::Edit,
                    before_revision: Some(1),
                    after_revision: Some(2),
                },
                before: None,
                after: Some(body.into()),
            },
            request: Some(RequestKey {
                id: req.into(),
                input_hash: "h".into(),
            }),
        }
    }

    #[test]
    fn prune_bounds_count_and_bytes_while_keeping_indexes_consistent() {
        let mut history = History::from(Vec::new());
        for i in 0..5 {
            history.push(sample(&format!("e{i}"), "c1", &format!("r{i}"), "short"));
        }
        history.prune_to(3, MAX_EDIT_BYTES);
        assert_eq!(history.records.len(), 3);
        assert!(history.get("e0").is_none());
        assert!(history.get("e1").is_none());
        assert!(history.request("r0").is_none());
        assert_eq!(history.get("e2").unwrap().detail.change.id, "e2");
        assert_eq!(history.latest("c1").unwrap().id, "e4");
        let page = history.page(Some("c1"), Some("e4"), 10).unwrap();
        assert_eq!(
            page.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            vec!["e3", "e2"]
        );

        // Byte cap keeps newest entry even if that single entry exceeds the byte budget.
        history.push(sample("big", "c2", "rbig", &"x".repeat(4096)));
        history.prune_to(10, 512);
        assert_eq!(history.records.len(), 1);
        assert_eq!(history.get("big").unwrap().detail.change.id, "big");
        assert_eq!(history.request("rbig").unwrap().detail.change.id, "big");
        assert!(history.latest("c1").is_none());

        // Rollback after prune works cleanly.
        history.push(sample("next", "c2", "rnext", "y"));
        history.rollback();
        assert_eq!(history.records.len(), 1);
        assert!(history.get("next").is_none());
        assert_eq!(history.latest("c2").unwrap().id, "big");
    }
}
