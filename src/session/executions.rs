use crate::{
    protocol::{ExecutionRecord, ExecutionSummary, Outcome, Output},
    storage::{self, EXECUTION_HISTORY_KEY, Notebook},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

const PAGE_SIZE: usize = 50;

pub(super) fn history_id(notebook: &Notebook) -> Option<&str> {
    notebook
        .metadata
        .get(EXECUTION_HISTORY_KEY)
        .and_then(Value::as_str)
        .filter(|id| valid_id(id))
}

pub(super) fn assign_id(notebook: &mut Notebook) {
    if history_id(notebook).is_none() {
        notebook
            .metadata
            .insert(EXECUTION_HISTORY_KEY.into(), Value::String(super::new_id()));
    }
}

pub(super) fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(super) struct History {
    directory: PathBuf,
}

impl History {
    pub(super) fn open(notebook: &Notebook, state: &Path) -> Result<Option<Self>> {
        let Some(id) = history_id(notebook) else {
            return Ok(None);
        };
        fs::create_dir_all(state)?;
        let root = state.join("executions");
        storage::private_dir(&root)?;
        let directory = root.join(id);
        storage::private_dir(&directory)?;
        Ok(Some(Self { directory }))
    }

    pub(super) fn start(&self, mut record: ExecutionRecord) -> Result<Receipt> {
        let name = format!(
            "{:016}-{}.json",
            record.summary.started_at_unix_ms, record.summary.id
        );
        let path = self.directory.join(name);
        let source = std::mem::take(&mut record.source);
        let source_path = self.source_path(&record.summary.id);
        storage::write_atomic(&source_path, source.as_bytes())?;
        if let Err(error) = storage::write_json(&path, &record) {
            let _ = storage::remove(&source_path);
            return Err(error);
        }
        Ok(Receipt { path, record })
    }

    pub(super) fn page(
        &self,
        cell: Option<&str>,
        before: Option<&str>,
    ) -> Result<(Vec<ExecutionSummary>, Option<String>)> {
        let paths = self.receipts()?;
        let after = match before {
            Some(id) => paths
                .iter()
                .position(|(_, candidate)| candidate == id)
                .map(|index| index + 1)
                .context("execution history cursor not found")?,
            None => 0,
        };
        let mut page = Vec::with_capacity(PAGE_SIZE);
        for (filename, _) in paths.into_iter().skip(after) {
            let Some(receipt) =
                storage::read_optional::<ExecutionRecord>(&self.directory.join(filename))?
            else {
                continue;
            };
            if cell.is_some_and(|id| id != receipt.summary.cell) {
                continue;
            }
            if page.len() == PAGE_SIZE {
                let next_before = page.last().map(|last: &ExecutionSummary| last.id.clone());
                return Ok((page, next_before));
            }
            page.push(receipt.summary);
        }
        Ok((page, None))
    }

    pub(super) fn read(&self, id: &str) -> Result<Option<ExecutionRecord>> {
        ensure!(valid_id(id), "invalid execution ID");
        let Some((filename, _)) = self
            .receipts()?
            .into_iter()
            .find(|(_, candidate)| candidate == id)
        else {
            return Ok(None);
        };
        let Some(mut record) =
            storage::read_optional::<ExecutionRecord>(&self.directory.join(filename))?
        else {
            return Ok(None);
        };
        record.source =
            fs::read_to_string(self.source_path(id)).context("read saved run source")?;
        Ok(Some(record))
    }

    fn source_path(&self, id: &str) -> PathBuf {
        self.directory.join(format!("{id}.source"))
    }

    fn receipts(&self) -> Result<Vec<(String, String)>> {
        let paths = match fs::read_dir(&self.directory) {
            Ok(paths) => paths,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        // SHORTCUT: Listing scans the filenames in one notebook's history.
        // Add an on-disk index if very long histories make this slow.
        let mut receipts = Vec::new();
        for entry in paths {
            let Ok(name) = entry?.file_name().into_string() else {
                continue;
            };
            if let Some((_, id)) = name
                .strip_suffix(".json")
                .and_then(|stem| stem.split_once('-'))
                && valid_id(id)
            {
                let id = id.to_owned();
                receipts.push((name, id));
            }
        }
        receipts.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        Ok(receipts)
    }
}

pub(super) struct Receipt {
    path: PathBuf,
    record: ExecutionRecord,
}

impl Receipt {
    pub(super) fn finish(
        mut self,
        outcome: Outcome,
        duration_ms: Option<u64>,
        outputs: &[Output],
    ) -> Result<()> {
        self.record.summary.outcome = outcome;
        self.record.summary.duration_ms = duration_ms;
        self.record.summary.output_count = outputs.len();
        self.record.output_previews = super::stream::run_output_previews(outputs);
        storage::write_json(&self.path, &self.record)
    }
}
