//! Explicit notebook and checkpoint operations. Keeping cells requires a separate preview.
use super::*;
use turbobook::branches::BranchRequest;

#[derive(Subcommand)]
pub(super) enum Checkpoint {
    /// Show available checkpoints and marked cells.
    List,
    /// Capture selected variables from the idle runtime.
    Create {
        #[arg(required = true)]
        names: Vec<String>,
    },
    /// Capture selected variables after this cell succeeds.
    Mark {
        cell: String,
        #[arg(required = true)]
        names: Vec<String>,
    },
    /// Stop making checkpoints after this cell runs.
    Unmark { cell: String },
    /// Protect a checkpoint from deletion.
    Pin { checkpoint: String },
    /// Allow deletion of an unused checkpoint.
    Unpin { checkpoint: String },
    /// Copy a remote checkpoint to the notebook host.
    Download { checkpoint: String },
    /// Remove an unused checkpoint.
    Delete {
        checkpoint: String,
        /// Permanently delete local checkpoint data, saved notebook copies, and the catalog entry without contacting Colab.
        #[arg(long, alias = "local-only")]
        prune: bool,
    },
    /// Set the storage limit in bytes.
    Budget { bytes: u64 },
}

impl From<Checkpoint> for BranchRequest {
    fn from(command: Checkpoint) -> Self {
        match command {
            Checkpoint::List => Self::ListCheckpoints,
            Checkpoint::Create { names } => Self::CreateCheckpoint { names },
            Checkpoint::Mark { cell, names } => Self::MarkCheckpoint { cell, names },
            Checkpoint::Unmark { cell } => Self::MarkCheckpoint {
                cell,
                names: Vec::new(),
            },
            Checkpoint::Pin { checkpoint } => Self::PinCheckpoint {
                checkpoint,
                pinned: true,
            },
            Checkpoint::Unpin { checkpoint } => Self::PinCheckpoint {
                checkpoint,
                pinned: false,
            },
            Checkpoint::Delete {
                checkpoint,
                prune: true,
            } => Self::PruneCheckpoint { checkpoint },
            Checkpoint::Delete {
                checkpoint,
                prune: false,
            } => Self::DeleteCheckpoint { checkpoint },
            Checkpoint::Download { checkpoint } => Self::DownloadCheckpoint { checkpoint },
            Checkpoint::Budget { bytes } => Self::SetBudget { bytes },
        }
    }
}

#[derive(Subcommand)]
pub(super) enum Branch {
    /// Show the notebook family and the active branch ID.
    List,
    /// Open a new notebook from an existing checkpoint.
    Create { checkpoint: String, name: String },
    /// Open a saved branch.
    Open { branch: String },
    /// Open a closed child using its downloaded checkpoint on the notebook host.
    RestoreDownloaded { branch: String },
    /// Compare the current notebook with another branch.
    Compare { branch: String },
    /// Preview selected child cells in the parent. Returns a review token.
    PreviewKeep {
        branch: String,
        #[arg(required = true)]
        cells: Vec<String>,
    },
    /// Insert previously reviewed source in the parent without running it.
    Keep { token: String },
    /// Stop a branch session and keep its saved notebook.
    Close { branch: String },
    /// Delete the specified branch after confirmation.
    Delete {
        branch: String,
        #[arg(long, required = true)]
        confirm: bool,
    },
}

impl From<Branch> for BranchRequest {
    fn from(command: Branch) -> Self {
        match command {
            Branch::List => Self::ListBranches,
            Branch::Create { checkpoint, name } => Self::CreateBranch { checkpoint, name },
            Branch::Open { branch } => Self::OpenBranch { branch },
            Branch::RestoreDownloaded { branch } => Self::RestoreDownloaded { branch },
            Branch::Compare { branch } => Self::CompareBranches { branch },
            Branch::PreviewKeep { branch, cells } => Self::PreviewKeep { branch, cells },
            Branch::Keep { token } => Self::KeepCells { token },
            Branch::Close { branch } => Self::CloseBranch { branch },
            Branch::Delete { branch, confirm } => Self::DeleteBranch { branch, confirm },
        }
    }
}
