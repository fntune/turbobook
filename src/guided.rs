//! The managed notebook agent and its explicit, user-visible effects.
use crate::protocol::CellKind;
use serde::{Deserialize, Serialize};

pub mod fx;

/// Use known installation directories. Never search a project folder or the current directory.
pub(crate) fn detect(program: &str) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let mut dirs = Vec::new();
    if let Some(home) = std::env::home_dir() {
        dirs.push(home.join(".local/bin"));
        if matches!(program, "fx" | "grok") {
            dirs.push(home.join(format!(".{program}/bin")));
        }
    }
    dirs.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].map(std::path::PathBuf::from));
    dirs.into_iter().map(|dir| dir.join(program)).find(|path| {
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Ask,
    Explore,
    Live,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Policy {
    pub mode: Mode,
    pub explore_turbo: bool,
    pub live_turbo: bool,
}

impl Policy {
    pub fn turbo(self) -> bool {
        match self.mode {
            Mode::Ask => false,
            Mode::Explore => self.explore_turbo,
            Mode::Live => self.live_turbo,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExploreOp {
    InspectRuntime,
    InspectVariable { name: String },
    CreateExploration { id: String, sandbox: bool },
    ImportVariables { id: String, names: Vec<String> },
    CloseExploration { id: String },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    #[serde(default, rename = "type")]
    pub kind: CellKind,
    pub source: String,
    pub cell: Option<String>,
    pub revision: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Branch {
        proposal: BranchProposal,
    },
    Preview {
        name: String,
    },
    Import {
        exploration: String,
        names: Vec<String>,
    },
    Experiment {
        exploration: String,
        source: String,
    },
    Cells {
        cells: Vec<Candidate>,
        run: bool,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Submission {
    pub turn: String,
    pub request_id: String,
    pub policy: Policy,
    pub anchor: Option<(String, u64)>,
    pub action: Action,
}

/// An agent can request a preview but cannot supply an approval token or a deletion confirmation.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum BranchProposal {
    CreateCheckpoint { names: Vec<String> },
    CreateBranch { checkpoint: String, name: String },
    CompareBranches { branch: String },
    KeepCells { branch: String, cells: Vec<String> },
    CloseBranch { branch: String },
    DeleteBranch { branch: String },
}

impl BranchProposal {
    pub fn child(&self) -> Option<&str> {
        match self {
            Self::CreateCheckpoint { .. } | Self::CreateBranch { .. } => None,
            Self::CompareBranches { branch }
            | Self::KeepCells { branch, .. }
            | Self::CloseBranch { branch }
            | Self::DeleteBranch { branch } => Some(branch),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Add,
    Run,
    Reject,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Review {
    pub id: String,
    pub actor: String,
    pub item: Submission,
    pub decision: Option<Decision>,
    pub runs: Vec<String>,
    pub cells: Vec<(String, u64)>,
}
