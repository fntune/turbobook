//! Notebook branch operations. A branch ID survives a server restart.
use crate::protocol::Cell;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};

/// The session's branch and checkpoint catalog must be fetched again.
pub const CATALOG_CHANGED: &str = "branch_catalog_changed";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum BranchRequest {
    ListCheckpoints,
    ListBranches,
    CreateCheckpoint { names: Vec<String> },
    MarkCheckpoint { cell: String, names: Vec<String> },
    PinCheckpoint { checkpoint: String, pinned: bool },
    DeleteCheckpoint { checkpoint: String },
    PruneCheckpoint { checkpoint: String },
    DownloadCheckpoint { checkpoint: String },
    SetBudget { bytes: u64 },
    CreateBranch { checkpoint: String, name: String },
    OpenBranch { branch: String },
    CompareBranches { branch: String },
    PreviewKeep { branch: String, cells: Vec<String> },
    KeepCells { token: String },
    RestoreDownloaded { branch: String },
    CloseBranch { branch: String },
    DeleteBranch { branch: String, confirm: bool },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct BranchInfo {
    pub id: String,
    pub name: String,
    pub parent: Option<String>,
    pub checkpoint: Option<String>,
    pub inherited: usize,
    pub path: Option<PathBuf>,
    pub session: Option<String>,
    pub available: bool,
    pub last_run: Option<String>,
    pub compute: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CheckpointInfo {
    pub id: String,
    pub branch: String,
    pub cell: String,
    pub run: String,
    pub created_ms: i64,
    pub names: Vec<String>,
    pub size_bytes: u64,
    pub pinned: bool,
    pub available: bool,
    pub location: String,
    pub downloaded: bool,
    #[serde(default)]
    pub colab: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Comparison {
    pub current: Vec<Cell>,
    pub other: Vec<Cell>,
    pub selected: Vec<String>,
    pub parent_changed: bool,
    pub token: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct BranchState {
    pub current: String,
    pub branches: Vec<BranchInfo>,
    pub checkpoints: Vec<CheckpointInfo>,
    pub marks: BTreeMap<String, Vec<String>>,
    pub opened: Option<BranchInfo>,
    pub comparison: Option<Comparison>,
    pub kept: Vec<String>,
    pub running: Option<String>,
    pub queue: Vec<String>,
    pub used_bytes: u64,
    pub budget_bytes: u64,
    pub notice: Option<String>,
}
